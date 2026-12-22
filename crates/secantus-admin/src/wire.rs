//! The server the console administers, reached as a driver reaches it: over
//! the MongoDB wire protocol, on a socket.
//!
//! This is [`Backend`] for `secantus-mdb-admin`, the console as a program
//! of its own. A [`Connection`] here is a TCP connection to the server
//! (TLS when the address says so), and a command of the console is an
//! `OP_MSG` on it, answered like any client's: the same access control, the
//! same log, the same `currentOp` row, under the name the console gives in
//! its first `hello` ([`APP_NAME`]).
//!
//! **The console has no privileges of its own.** On a server with access
//! control its operator logs in on the console's page, which is the
//! server's own SCRAM-SHA-256 run on that operator's connection
//! ([`crate::session::log_in`]). The password is used for that one
//! conversation and not kept. What is kept, in memory and for as long as
//! the session lasts, is what the conversation derived from it
//! ([`crate::scram::SaltedKeys`]): a second connection of the same user
//! ([`Connection::another`]), and the first one after its socket was lost,
//! authenticate with those, as the connections of a driver's pool do.
//!
//! A socket that fails is closed and the command it was carrying answered
//! with an error: a command is never sent twice, since the first may have
//! run. The next command on the connection opens a new socket.
//!
//! The query history is the console's own, in files on the console's
//! machine ([`crate::filehistory`]): nothing is written to the server that
//! is not a command of whoever is logged in.

use std::collections::HashSet;
use std::io::{self, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bson::{doc, Bson, Document};
use percent_encoding::percent_decode_str;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, StreamOwned};
use secantus_core::bsondoc;

use crate::backend::{
    Backend, BackendError, Connection, Credential, HistoryEntry, ServerInfo, APP_NAME, UNANSWERED,
};
use crate::filehistory::FileHistory;
use crate::session;

/// mongod's port.
pub const DEFAULT_PORT: u16 = 27017;

/// `OP_MSG`.
const OP_MSG: i32 = 2013;

/// The largest message a server sends (`maxMessageSizeBytes`, 48 MB), and a
/// little: a length beyond it is not a message.
const MOST_MESSAGE: usize = 48_000_000 + 16 * 1024;

/// How long a connection attempt may take.
const CONNECT_PATIENCE: Duration = Duration::from_secs(10);

/// How a server's TLS certificate is checked, and what the console shows
/// of itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsOptions {
    /// The certificate authorities trusted to have signed the server's
    /// certificate, as PEM (`tlsCAFile`).
    pub ca_file: Option<PathBuf>,
    /// The console's own certificate and key, as PEM in one file, for a
    /// server that asks its clients for one (`tlsCertificateKeyFile`).
    pub certificate_key_file: Option<PathBuf>,
    /// Accept any certificate (`tlsAllowInvalidCertificates`): the
    /// connection is encrypted and the server is not identified.
    pub allow_invalid_certificates: bool,
    /// Accept a certificate that is for another host name
    /// (`tlsAllowInvalidHostnames`).
    pub allow_invalid_hostnames: bool,
}

/// The server to administer: one host and port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// A host name or an IP address.
    pub host: String,
    /// The wire-protocol port.
    pub port: u16,
    /// `Some` when the connection is TLS.
    pub tls: Option<TlsOptions>,
}

fn truthy(option: &str, value: &str) -> Result<bool, String> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!("{option} is true or false, not {other:?}")),
    }
}

impl Target {
    /// `host:port`, an IPv6 address in brackets.
    pub fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Read a `mongodb://host[:port][/][?options]` connection string, or a
    /// bare `host[:port]`.
    ///
    /// One server: a list of hosts and `mongodb+srv://` are refused, since
    /// the console administers the server it is pointed at and discovers no
    /// other. A user name or password in the string is refused too: under
    /// access control the operator logs in on the console's page, and a
    /// password on a command line is read by every process list. The
    /// options understood are the TLS ones; any other is refused by name
    /// rather than silently dropped.
    pub fn parse(text: &str) -> Result<Target, String> {
        if text.starts_with("mongodb+srv://") {
            return Err(
                "mongodb+srv:// names a cluster to discover; give the one server's \
                 mongodb://host:port"
                    .to_string(),
            );
        }
        let rest = text.strip_prefix("mongodb://").unwrap_or(text);
        if rest.contains("://") {
            return Err(format!("{text:?} is not a mongodb:// connection string"));
        }
        let (rest, query) = match rest.split_once('?') {
            Some((rest, query)) => (rest, Some(query)),
            None => (rest, None),
        };
        // What follows the first slash is a default database, which the
        // console has no use for: it names the database on every page.
        let hosts = rest.split_once('/').map_or(rest, |(hosts, _)| hosts);
        if hosts.contains('@') {
            return Err(
                "a user name or password in the connection string is not used: on a server \
                 with access control, log in on the console's page"
                    .to_string(),
            );
        }
        if hosts.contains(',') {
            return Err(
                "the console administers one server: give one host, not a list".to_string(),
            );
        }
        if hosts.contains('%') || hosts.ends_with(".sock") {
            return Err("a Unix socket path is not supported: give host:port".to_string());
        }
        let (host, port) = match hosts.strip_prefix('[') {
            // `[::1]:27017`.
            Some(bracketed) => {
                let (host, after) = bracketed
                    .split_once(']')
                    .ok_or_else(|| format!("{hosts:?} has an unclosed ["))?;
                match after.strip_prefix(':') {
                    Some(port) => (host, Some(port)),
                    None if after.is_empty() => (host, None),
                    None => return Err(format!("{hosts:?} is not host:port")),
                }
            }
            None => match hosts.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (hosts, None),
            },
        };
        if host.is_empty() {
            return Err(format!("{text:?} names no host"));
        }
        let port = match port {
            Some(port) => port
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| format!("{port:?} is not a port"))?,
            None => DEFAULT_PORT,
        };

        let mut tls = false;
        let mut options = TlsOptions::default();
        let mut named_tls_option = None;
        for pair in query
            .unwrap_or("")
            .split('&')
            .filter(|pair| !pair.is_empty())
        {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = percent_decode_str(value)
                .decode_utf8()
                .map_err(|_| format!("the value of {name} is not UTF-8"))?;
            match name.to_ascii_lowercase().as_str() {
                "tls" | "ssl" => tls = truthy(name, &value)?,
                "tlscafile" => {
                    options.ca_file = Some(PathBuf::from(value.as_ref()));
                    named_tls_option = Some(name);
                }
                "tlscertificatekeyfile" => {
                    options.certificate_key_file = Some(PathBuf::from(value.as_ref()));
                    named_tls_option = Some(name);
                }
                "tlsallowinvalidcertificates" => {
                    options.allow_invalid_certificates = truthy(name, &value)?;
                    named_tls_option = Some(name);
                }
                "tlsallowinvalidhostnames" => {
                    options.allow_invalid_hostnames = truthy(name, &value)?;
                    named_tls_option = Some(name);
                }
                "tlsinsecure" => {
                    let insecure = truthy(name, &value)?;
                    options.allow_invalid_certificates = insecure;
                    options.allow_invalid_hostnames = insecure;
                    named_tls_option = Some(name);
                }
                // One server, reached directly, is all there is.
                "directconnection" => {
                    if !truthy(name, &value)? {
                        return Err(
                            "directConnection=false asks for a topology to be discovered; \
                             the console connects to the one server named"
                                .to_string(),
                        );
                    }
                }
                _ => {
                    return Err(format!(
                        "the connection string option {name} is not supported by the console"
                    ))
                }
            }
        }
        if !tls {
            if let Some(name) = named_tls_option {
                return Err(format!("{name} is given without tls=true"));
            }
            return Ok(Target {
                host: host.to_string(),
                port,
                tls: None,
            });
        }
        if options.ca_file.is_none() && !options.allow_invalid_certificates {
            return Err(
                "tls=true needs tlsCAFile, the certificate authority that signed the \
                 server's certificate (or tlsAllowInvalidCertificates=true, which leaves \
                 the server unidentified)"
                    .to_string(),
            );
        }
        Ok(Target {
            host: host.to_string(),
            port,
            tls: Some(options),
        })
    }
}

fn failed(what: impl std::fmt::Display) -> BackendError {
    BackendError(what.to_string())
}

/// Accepts any certificate: `tlsAllowInvalidCertificates`. The handshake's
/// signatures are still checked, so the peer holds the key of the
/// certificate it showed; whose certificate that is, is not.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Checks the certificate against the trusted authorities and not against
/// the host name: `tlsAllowInvalidHostnames`.
#[derive(Debug)]
struct AnyHostname(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for AnyHostname {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            // The name is the one thing let go; the variant's name is
            // matched as text because its shape differs between releases
            // of the library.
            Err(rustls::Error::InvalidCertificate(why))
                if format!("{why:?}").starts_with("NotValidForName") =>
            {
                Ok(ServerCertVerified::assertion())
            }
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

fn pem(path: &Path) -> Result<BufReader<std::fs::File>, BackendError> {
    std::fs::File::open(path)
        .map(BufReader::new)
        .map_err(|e| failed(format!("{} could not be opened: {e}", path.display())))
}

fn tls_config(options: &TlsOptions) -> Result<ClientConfig, BackendError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| failed(format!("TLS could not be set up: {e}")))?;

    let mut roots = RootCertStore::empty();
    if let Some(path) = &options.ca_file {
        for cert in rustls_pemfile::certs(&mut pem(path)?) {
            let cert = cert
                .map_err(|e| failed(format!("{} is not PEM certificates: {e}", path.display())))?;
            roots.add(cert).map_err(|e| {
                failed(format!(
                    "a certificate of {} is not usable: {e}",
                    path.display()
                ))
            })?;
        }
        if roots.is_empty() {
            return Err(failed(format!("{} holds no certificate", path.display())));
        }
    }
    let builder = if options.allow_invalid_certificates {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider.clone())))
    } else if options.allow_invalid_hostnames {
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .map_err(|e| failed(format!("the certificate authorities are not usable: {e}")))?;
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyHostname(verifier)))
    } else {
        builder.with_root_certificates(roots)
    };

    match &options.certificate_key_file {
        None => Ok(builder.with_no_client_auth()),
        Some(path) => {
            let chain = rustls_pemfile::certs(&mut pem(path)?)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| failed(format!("{} is not PEM: {e}", path.display())))?;
            let key = rustls_pemfile::private_key(&mut pem(path)?)
                .map_err(|e| failed(format!("{} is not PEM: {e}", path.display())))?
                .ok_or_else(|| failed(format!("{} holds no private key", path.display())))?;
            if chain.is_empty() {
                return Err(failed(format!("{} holds no certificate", path.display())));
            }
            builder.with_client_auth_cert(chain, key).map_err(|e| {
                failed(format!(
                    "the certificate and key of {} are not usable: {e}",
                    path.display()
                ))
            })
        }
    }
}

/// An open socket to the server.
enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(stream) => stream.read(buf),
            Stream::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(stream) => stream.write(buf),
            Stream::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(stream) => stream.flush(),
            Stream::Tls(stream) => stream.flush(),
        }
    }
}

/// One command sent and its reply read.
fn exchange(
    stream: &mut Stream,
    request_id: i32,
    db: &str,
    command: &Document,
) -> Result<Document, BackendError> {
    let mut body = command.clone();
    body.insert("$db", db);
    let body = bsondoc::to_vec(&body)
        .map_err(|e| failed(format!("the command could not be encoded: {e}")))?;
    // Header, flag bits (none), one section of kind 0: the command.
    let length = 16 + 4 + 1 + body.len();
    if length > MOST_MESSAGE {
        return Err(failed(format!(
            "the command is {length} bytes, more than a server accepts"
        )));
    }
    let mut message = Vec::with_capacity(length);
    message.extend_from_slice(&(length as i32).to_le_bytes());
    message.extend_from_slice(&request_id.to_le_bytes());
    message.extend_from_slice(&0i32.to_le_bytes());
    message.extend_from_slice(&OP_MSG.to_le_bytes());
    message.extend_from_slice(&0u32.to_le_bytes());
    message.push(0);
    message.extend_from_slice(&body);
    let lost = |e: io::Error| failed(format!("the connection to the server was lost: {e}"));
    stream.write_all(&message).map_err(lost)?;
    stream.flush().map_err(lost)?;

    // The command is sent. A connection closed before the first byte of a
    // reply is the server's answer to a `shutdown` it accepts, and is said
    // apart from a connection lost at any other point.
    let mut header = [0u8; 16];
    stream.read_exact(&mut header).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted => failed(format!("{UNANSWERED}: {e}")),
        _ => lost(e),
    })?;
    let word = |at: usize| {
        i32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    let (length, response_to, op_code) = (word(0), word(8), word(12));
    // At least the flag bits, a section's kind and an empty document.
    let length = usize::try_from(length)
        .ok()
        .filter(|length| (16 + 4 + 1 + 5..=MOST_MESSAGE).contains(length))
        .ok_or_else(|| failed(format!("the server sent a message of length {length}")))?;
    let mut reply = vec![0u8; length - 16];
    stream.read_exact(&mut reply).map_err(lost)?;
    if op_code != OP_MSG {
        return Err(failed(format!(
            "the server answered with opcode {op_code}, not OP_MSG"
        )));
    }
    if response_to != request_id {
        return Err(failed(format!(
            "the server answered request {response_to}, not {request_id}"
        )));
    }
    // After the flag bits, the reply's one section of kind 0. A checksum,
    // had the server been asked for one, would follow it; `from_bytes`
    // reads the one document and no further.
    if reply[4] != 0 {
        return Err(failed(format!(
            "the server's reply starts with a section of kind {}",
            reply[4]
        )));
    }
    bsondoc::from_bytes(&reply[5..])
        .map_err(|e| failed(format!("the reply could not be decoded: {e}")))
}

/// What is the same for every connection to the server.
struct Link {
    target: Target,
    tls: Option<Arc<ClientConfig>>,
    request_ids: AtomicI32,
    /// The server's ids of the console's open sockets (`connectionId`, as
    /// `hello` gave each): how a row of `currentOp` is known for one of the
    /// console's own. An id leaves with its socket, so one the server
    /// gives out again after a restart is not taken for the console's.
    own: Mutex<HashSet<i64>>,
}

/// An open socket and the server's id for it.
struct Socket {
    stream: Stream,
    id: Option<i64>,
    link: Arc<Link>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.link
                .own
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        }
    }
}

impl Link {
    fn next_id(&self) -> i32 {
        // Positive, as drivers' are; it wraps long before it matters.
        self.request_ids.fetch_add(1, Ordering::Relaxed) & i32::MAX
    }

    /// A socket to the server, its first `hello` exchanged: the client
    /// metadata that names the console in `currentOp`, the profiler and the
    /// log goes with it, as a driver's does.
    fn open(self: &Arc<Link>) -> Result<Socket, BackendError> {
        let address = self.target.address();
        let unreachable = |e: &dyn std::fmt::Display| {
            failed(format!("no connection to the server at {address}: {e}"))
        };
        let mut last = None;
        let mut tcp = None;
        for candidate in (self.target.host.as_str(), self.target.port)
            .to_socket_addrs()
            .map_err(|e| unreachable(&e))?
        {
            match TcpStream::connect_timeout(&candidate, CONNECT_PATIENCE) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        let tcp = match (tcp, last) {
            (Some(tcp), _) => tcp,
            (None, Some(e)) => return Err(unreachable(&e)),
            (None, None) => return Err(unreachable(&"the host name has no address")),
        };
        // Commands are small and wait for their replies.
        tcp.set_nodelay(true).map_err(|e| unreachable(&e))?;
        let mut stream = match &self.tls {
            None => Stream::Plain(tcp),
            Some(config) => {
                let name = ServerName::try_from(self.target.host.clone())
                    .map_err(|e| unreachable(&format!("not a name TLS can check: {e}")))?;
                let session =
                    ClientConnection::new(config.clone(), name).map_err(|e| unreachable(&e))?;
                Stream::Tls(Box::new(StreamOwned::new(session, tcp)))
            }
        };
        let hello = doc! {
            "hello": 1,
            "client": {
                "application": {"name": APP_NAME},
                "driver": {"name": "secantus-admin", "version": crate::VERSION},
                "os": {"type": std::env::consts::OS},
            },
        };
        let reply =
            exchange(&mut stream, self.next_id(), "admin", &hello).map_err(|e| unreachable(&e))?;
        if !is_ok(&reply) {
            return Err(unreachable(&format!(
                "it refused hello: {}",
                reply.get_str("errmsg").unwrap_or("no errmsg")
            )));
        }
        let id = match reply.get("connectionId") {
            Some(Bson::Int32(id)) => Some(i64::from(*id)),
            Some(Bson::Int64(id)) => Some(*id),
            _ => None,
        };
        if let Some(id) = id {
            self.own
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id);
        }
        Ok(Socket {
            stream,
            id,
            link: self.clone(),
        })
    }
}

fn is_ok(reply: &Document) -> bool {
    match reply.get("ok") {
        Some(Bson::Double(n)) => *n == 1.0,
        Some(Bson::Int32(n)) => *n == 1,
        Some(Bson::Int64(n)) => *n == 1,
        _ => false,
    }
}

/// One client of the server: a socket, opened when first needed and again
/// after it is lost.
struct WireConnection {
    link: Arc<Link>,
    /// The socket, and the turn: held while a command runs.
    socket: Mutex<Option<Socket>>,
    /// Who logged in on this connection, to be it again on a new socket.
    credential: Mutex<Option<Credential>>,
}

impl WireConnection {
    fn new(link: Arc<Link>, credential: Option<Credential>) -> Arc<WireConnection> {
        Arc::new(WireConnection {
            link,
            socket: Mutex::new(None),
            credential: Mutex::new(credential),
        })
    }

    fn credential(&self) -> Option<Credential> {
        self.credential
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// A new socket, authenticated as whoever logged in on this connection.
    fn open(&self) -> Result<Socket, BackendError> {
        let mut socket = self.link.open()?;
        if let Some(credential) = self.credential() {
            let link = &self.link;
            session::log_in_again(
                &mut |db, command| exchange(&mut socket.stream, link.next_id(), db, command),
                &credential,
            )
            .map_err(|e| {
                let why = match e {
                    session::LoginError::Refused { detail, .. } => detail,
                    session::LoginError::Failed(detail) => detail,
                };
                failed(format!(
                    "the server at {} no longer accepts the login of {}@{}: {why}. \
                     Log out and log in again.",
                    link.target.address(),
                    credential.user,
                    credential.db
                ))
            })?;
        }
        Ok(socket)
    }
}

impl Connection for WireConnection {
    fn run_command(&self, db: &str, command: &Document) -> Result<Document, BackendError> {
        let mut kept = self.socket.lock().unwrap_or_else(|e| e.into_inner());
        let mut socket = match kept.take() {
            Some(socket) => socket,
            None => self.open()?,
        };
        // A socket that failed is not put back: the next command opens one.
        let reply = exchange(&mut socket.stream, self.link.next_id(), db, command)?;
        *kept = Some(socket);
        Ok(reply)
    }

    fn another(&self) -> Arc<dyn Connection> {
        WireConnection::new(self.link.clone(), self.credential())
    }

    fn logged_in(&self, credential: Credential) {
        *self.credential.lock().unwrap_or_else(|e| e.into_inner()) = Some(credential);
    }
}

/// The server at a [`Target`], and the console's own history files.
pub struct WireBackend {
    link: Arc<Link>,
    info: ServerInfo,
    history: FileHistory,
}

impl WireBackend {
    /// Connect to the server at `target` and learn what it is. The server
    /// must be running: a console that cannot reach it does not start.
    ///
    /// `history_dir` is where the query page's history is kept; `None`
    /// keeps none.
    pub fn open(target: Target, history_dir: Option<PathBuf>) -> Result<WireBackend, BackendError> {
        let tls = match &target.tls {
            Some(options) => Some(Arc::new(tls_config(options)?)),
            None => None,
        };
        let link = Arc::new(Link {
            target,
            tls,
            request_ids: AtomicI32::new(1),
            own: Mutex::new(HashSet::new()),
        });
        let mut socket = link.open()?;
        let mut ask =
            |command: Document| exchange(&mut socket.stream, link.next_id(), "admin", &command);

        let hello = ask(doc! {"hello": 1})?;
        let build = ask(doc! {"buildInfo": 1})?;
        // The server's own version where it says one (`secantusVersion`),
        // and otherwise the one every server says.
        let version = build
            .get_str("secantusVersion")
            .or_else(|_| build.get_str("version"))
            .unwrap_or("unknown")
            .to_string();
        // Whether clients must authenticate: asked the way a client finds
        // out, by a command that needs it. `listDatabases` is refused with
        // Unauthorized (13) by a server with access control, the localhost
        // exception included, which allows the first user's creation only.
        let listing = ask(doc! {"listDatabases": 1, "nameOnly": true})?;
        let auth_enabled = if is_ok(&listing) {
            false
        } else if matches!(listing.get("code"), Some(Bson::Int32(13))) {
            true
        } else {
            return Err(failed(format!(
                "the server at {} refused listDatabases: {}",
                link.target.address(),
                listing.get_str("errmsg").unwrap_or("no errmsg")
            )));
        };
        // Where the store is, when the server will say: with access
        // control it tells only a user who may ask, and no one has logged
        // in yet.
        let storage_path = ask(doc! {"getCmdLineOpts": 1})
            .ok()
            .filter(is_ok)
            .and_then(|options| {
                options
                    .get_document("parsed")
                    .and_then(|parsed| parsed.get_document("storage"))
                    .and_then(|storage| storage.get_str("dbPath"))
                    .map(str::to_string)
                    .ok()
            });
        let info = ServerInfo {
            version,
            address: link.target.address(),
            storage_path,
            replica_set: hello.get_str("setName").ok().map(str::to_string),
            auth_enabled,
            tls_enabled: link.tls.is_some(),
        };
        let history =
            FileHistory::new(history_dir.map(|dir| dir.join(history_folder(&link.target))));
        Ok(WireBackend {
            link,
            info,
            history,
        })
    }
}

/// The folder of one server's history under the history directory: its
/// address, with what a file name cannot hold replaced.
fn history_folder(target: &Target) -> String {
    format!("{}_{}", target.host, target.port)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

impl Backend for WireBackend {
    fn connect(&self) -> Arc<dyn Connection> {
        WireConnection::new(self.link.clone(), None)
    }

    fn server_info(&self) -> ServerInfo {
        self.info.clone()
    }

    fn is_own_connection(&self, connection_id: i64) -> bool {
        self.link
            .own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&connection_id)
    }

    fn history_record(&self, owner: &str, kind: &str, payload: &str) -> Result<(), BackendError> {
        self.history.record(owner, kind, payload)
    }

    fn history_recent(&self, owner: &str, limit: usize) -> Result<Vec<HistoryEntry>, BackendError> {
        self.history.recent(owner, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(host: &str, port: u16) -> Target {
        Target {
            host: host.to_string(),
            port,
            tls: None,
        }
    }

    #[test]
    fn a_connection_string_names_one_host_and_port() {
        for (text, host, port) in [
            ("mongodb://127.0.0.1:27018", "127.0.0.1", 27018),
            ("mongodb://db.example", "db.example", 27017),
            ("mongodb://db.example/", "db.example", 27017),
            (
                "mongodb://db.example:1/app?directConnection=true",
                "db.example",
                1,
            ),
            ("localhost:27018", "localhost", 27018),
            ("localhost", "localhost", 27017),
            ("mongodb://[::1]:27018", "::1", 27018),
            ("mongodb://[::1]", "::1", 27017),
        ] {
            assert_eq!(Target::parse(text), Ok(plain(host, port)), "{text}");
        }
        assert_eq!(plain("::1", 27018).address(), "[::1]:27018");
        assert_eq!(plain("db.example", 1).address(), "db.example:1");
    }

    #[test]
    fn what_the_console_does_not_do_is_refused_by_name() {
        for (text, why) in [
            ("mongodb+srv://cluster.example", "mongodb+srv"),
            ("mongodb://a:1,b:2", "one host"),
            (
                "mongodb://user:secret@host:1",
                "log in on the console's page",
            ),
            ("mongodb://user@host:1", "log in on the console's page"),
            ("mongodb://%2Ftmp%2Fmongodb-27017.sock", "Unix socket"),
            ("http://host:1", "not a mongodb://"),
            ("mongodb://:27017", "names no host"),
            ("mongodb://host:0", "not a port"),
            ("mongodb://host:70000", "not a port"),
            ("mongodb://host:abc", "not a port"),
            ("mongodb://[::1", "unclosed"),
            (
                "mongodb://host/?replicaSet=rs0",
                "replicaSet is not supported",
            ),
            (
                "mongodb://host/?authSource=admin",
                "authSource is not supported",
            ),
            (
                "mongodb://host/?directConnection=false",
                "directConnection=false",
            ),
            ("mongodb://host/?tls=maybe", "true or false"),
            ("mongodb://host/?tlsCAFile=ca.pem", "without tls=true"),
            ("mongodb://host/?tls=true", "needs tlsCAFile"),
        ] {
            let refused = Target::parse(text).expect_err(text);
            assert!(refused.contains(why), "{text}: {refused}");
        }
        // A refusal does not repeat a password.
        let refused = Target::parse("mongodb://user:s3cret@host:1").unwrap_err();
        assert!(!refused.contains("s3cret"), "{refused}");
    }

    #[test]
    fn the_tls_options_are_read() {
        let target =
            Target::parse("mongodb://host:1/?tls=true&tlsCAFile=%2Fetc%2Fca%20file.pem").unwrap();
        assert_eq!(
            target.tls,
            Some(TlsOptions {
                ca_file: Some(PathBuf::from("/etc/ca file.pem")),
                ..TlsOptions::default()
            })
        );
        let target = Target::parse(
            "mongodb://host/?ssl=true&tlsCAFile=ca.pem&tlsCertificateKeyFile=me.pem\
             &tlsAllowInvalidHostnames=true",
        )
        .unwrap();
        assert_eq!(
            target.tls,
            Some(TlsOptions {
                ca_file: Some(PathBuf::from("ca.pem")),
                certificate_key_file: Some(PathBuf::from("me.pem")),
                allow_invalid_certificates: false,
                allow_invalid_hostnames: true,
            })
        );
        let insecure = Target::parse("mongodb://host/?tls=true&tlsInsecure=true").unwrap();
        assert_eq!(
            insecure.tls,
            Some(TlsOptions {
                allow_invalid_certificates: true,
                allow_invalid_hostnames: true,
                ..TlsOptions::default()
            })
        );
        assert_eq!(
            Target::parse("mongodb://host/?tls=false"),
            Ok(plain("host", 27017))
        );
    }

    #[test]
    fn a_servers_history_folder_is_a_plain_file_name() {
        assert_eq!(
            history_folder(&plain("127.0.0.1", 27017)),
            "127.0.0.1_27017"
        );
        assert_eq!(history_folder(&plain("::1", 1)), "__1_1");
        assert_eq!(history_folder(&plain("a/b\\c", 1)), "a_b_c_1");
    }
}
