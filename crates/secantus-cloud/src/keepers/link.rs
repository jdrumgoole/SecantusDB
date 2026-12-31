//! A connection between a gateway and a keeper: how each proves to the other
//! that it knows the shared token, and the gateway's end of it, which is made
//! again whenever it breaks.
//!
//! ```text
//! keeper   magic(8) keeper(16) nonce(32)
//! gateway  nonce(32) HMAC-SHA256(token, "gateway" keeper nonce nonce)
//! keeper   HMAC-SHA256(token, "keeper" keeper nonce nonce)
//! ```
//!
//! The token never crosses the network. What follows is neither secret nor
//! signed by it: that is what TLS is for.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};
use tokio_rustls::rustls;
use tokio_rustls::TlsConnector;

use super::wire::{damaged, head, whole, Ballot, KeeperId, Reply, Request, StoreId, HEAD};

const MAGIC: &[u8; 8] = b"SVLOGK\x01\n";
/// The shortest token taken: whoever sees a handshake can try others against
/// it at leisure.
pub const LEAST_TOKEN: usize = 32;
/// How long connecting, and then proving who one is, may take.
pub(super) const GREETING: Duration = Duration::from_secs(5);
/// A keeper that has answered nothing for so long, with something asked of
/// it, is taken for gone.
const SILENT: Duration = Duration::from_secs(20);
/// Between tries to connect, at first and at most.
const AGAIN: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(1));
/// What may wait to be sent to one keeper beyond what waits for the store: that
/// is in memory whether it waits here or not. Past this the keeper starts
/// again, on what waits by then.
const QUEUE: usize = 128 << 20;

pub(super) trait Pipe: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Pipe for T {}

#[derive(Clone)]
pub struct Token(Arc<[u8]>);

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token")
    }
}

impl Token {
    pub fn read(flag: &str, path: &Path) -> Result<Token, String> {
        let named = |e: &dyn std::fmt::Display| format!("{flag} {}: {e}", path.display());
        let text = std::fs::read_to_string(path).map_err(|e| named(&e))?;
        let token = text.trim();
        if token.len() < LEAST_TOKEN {
            return Err(named(&format!(
                "a token is {LEAST_TOKEN} characters or more, such as `openssl rand -hex 32` makes"
            )));
        }
        Ok(Token(token.as_bytes().into()))
    }

    fn mac(&self, who: &[u8], keeper: &KeeperId, theirs: &[u8], ours: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::new_from_slice(&self.0).expect("HMAC takes a key of any length");
        for part in [who, keeper, theirs, ours] {
            mac.update(part);
        }
        mac
    }
}

fn stranger(who: &str) -> io::Error {
    let why = format!("the {who} does not have the same token");
    io::Error::new(io::ErrorKind::PermissionDenied, why)
}

/// The gateway's part of the greeting. Returns who the keeper is.
async fn greet<S: Pipe + ?Sized>(stream: &mut S, token: &Token) -> io::Result<KeeperId> {
    let mut hello = [0; 56];
    stream.read_exact(&mut hello).await?;
    if &hello[..8] != MAGIC {
        return Err(damaged("it is not a log keeper of this version"));
    }
    let mut id = KeeperId::default();
    id.copy_from_slice(&hello[8..24]);
    let nonce: [u8; 32] = rand::random();
    let proof = token.mac(b"gateway", &id, &hello[24..], &nonce).finalize();
    stream.write_all(&nonce).await?;
    stream.write_all(&proof.into_bytes()).await?;
    stream.flush().await?;
    let mut answer = [0; 32];
    stream.read_exact(&mut answer).await.map_err(|e| {
        // A keeper hangs up on a proof that is wrong.
        match e.kind() {
            io::ErrorKind::UnexpectedEof => stranger("keeper"),
            _ => e,
        }
    })?;
    let proof = token.mac(b"keeper", &id, &hello[24..], &nonce);
    proof
        .verify_slice(&answer)
        .map_err(|_| stranger("keeper"))?;
    Ok(id)
}

/// The keeper's part of it.
pub(super) async fn greeted<S: Pipe + ?Sized>(
    stream: &mut S,
    token: &Token,
    id: &KeeperId,
) -> io::Result<()> {
    let nonce: [u8; 32] = rand::random();
    let mut hello = MAGIC.to_vec();
    hello.extend_from_slice(id);
    hello.extend_from_slice(&nonce);
    stream.write_all(&hello).await?;
    stream.flush().await?;
    let mut answer = [0; 64];
    stream.read_exact(&mut answer).await?;
    let (theirs, proof) = answer.split_at(32);
    let expected = token.mac(b"gateway", id, &nonce, theirs);
    expected
        .verify_slice(proof)
        .map_err(|_| stranger("gateway"))?;
    let proof = token.mac(b"keeper", id, &nonce, theirs).finalize();
    stream.write_all(&proof.into_bytes()).await?;
    stream.flush().await
}

/// The body of the next frame.
pub(super) async fn receive<R: AsyncRead + Unpin>(from: &mut R) -> io::Result<Vec<u8>> {
    let mut start = [0; HEAD];
    from.read_exact(&mut start).await?;
    let (len, crc) = head(start)?;
    let mut body = vec![0; len];
    from.read_exact(&mut body).await?;
    whole(&body, crc)?;
    Ok(body)
}

/// Where a keeper is and how to reach it.
#[derive(Clone)]
pub struct Address {
    /// `host:port`.
    pub at: String,
    pub token: Token,
    pub tls: Option<TlsConnector>,
}

impl std::fmt::Debug for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Address({:?}, tls: {})", self.at, self.tls.is_some())
    }
}

/// TLS to keepers whose certificates come from the authority in `ca`.
pub fn tls(ca: &Path) -> io::Result<TlsConnector> {
    let named = |e: &dyn std::fmt::Display| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: {e}", ca.display()),
        )
    };
    let file = std::fs::File::open(ca).map_err(|e| named(&e))?;
    let mut roots = rustls::RootCertStore::empty();
    for certificate in rustls_pemfile::certs(&mut io::BufReader::new(file)) {
        roots
            .add(certificate.map_err(|e| named(&e))?)
            .map_err(|e| named(&e))?;
    }
    if roots.is_empty() {
        return Err(named(&"no certificate in it"));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| named(&e))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

impl Address {
    async fn connect(&self) -> io::Result<(KeeperId, Box<dyn Pipe>)> {
        let connecting = async {
            let stream = TcpStream::connect(&self.at).await?;
            stream.set_nodelay(true)?;
            let mut stream: Box<dyn Pipe> = match &self.tls {
                None => Box::new(stream),
                Some(tls) => {
                    let host = self.at.rsplit_once(':').map_or(&*self.at, |(host, _)| host);
                    let host = host
                        .trim_start_matches('[')
                        .trim_end_matches(']')
                        .to_owned();
                    let name = rustls::pki_types::ServerName::try_from(host)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                    Box::new(tls.connect(name, stream).await?)
                }
            };
            let id = greet(&mut *stream, &self.token).await?;
            Ok((id, stream))
        };
        tokio::time::timeout(GREETING, connecting)
            .await
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
    }

    /// Who is there, the highest ballot it has seen, and whose log it has.
    pub async fn look(&self) -> io::Result<(KeeperId, Ballot, StoreId)> {
        let (id, mut stream) = self.connect().await?;
        stream.write_all(&Request::Look.encode()).await?;
        stream.flush().await?;
        let answer = tokio::time::timeout(GREETING, receive(&mut stream)).await;
        match Reply::decode(&answer.map_err(|_| io::ErrorKind::TimedOut)??)? {
            Reply::Seen { ballot, store } => Ok((id, ballot, store)),
            _ => Err(damaged("another question's answer")),
        }
    }
}

/// What goes to a keeper while a connection to it stands.
#[derive(Clone)]
pub struct Outbox {
    queue: mpsc::UnboundedSender<Request>,
    bytes: Arc<AtomicUsize>,
    full: Arc<Notify>,
}

impl Outbox {
    /// `waits`: how many bytes wait for the store, of all volumes.
    pub fn send(&self, request: Request, waits: usize) {
        let size = request.size();
        let queued = self.bytes.fetch_add(size, Ordering::Relaxed) + size;
        if size > 0 && queued > QUEUE + waits {
            self.full.notify_one();
            return;
        }
        // One that is gone is told of as such.
        let _ = self.queue.send(request);
    }
}

/// Whoever wants to hear from the keepers.
pub trait Heard: Send + Sync + 'static {
    /// A connection stands to who says it is `id`. Its number, or why nothing
    /// is to be said to it.
    fn up(&self, keeper: usize, id: KeeperId, out: Outbox) -> Result<u64, String>;
    fn reply(&self, keeper: usize, epoch: u64, reply: Reply);
    fn down(&self, keeper: usize, epoch: u64);
}

/// Stay connected to one keeper. Never returns.
pub async fn keep(keeper: usize, address: Address, hub: Arc<dyn Heard>, delay: Duration) {
    let mut pause = AGAIN.0;
    let mut said = String::new();
    loop {
        let why = match address.connect().await {
            Ok((id, stream)) => {
                let (queue, waiting) = mpsc::unbounded_channel();
                let out = Outbox {
                    queue,
                    bytes: Arc::default(),
                    full: Arc::default(),
                };
                match hub.up(keeper, id, out.clone()) {
                    Ok(epoch) => {
                        if !said.is_empty() {
                            log::info!("log keeper {}: connected", address.at);
                            said.clear();
                        }
                        pause = AGAIN.0;
                        let heard = Heeded::new(hub.clone(), keeper, epoch, delay);
                        let why = converse(stream, out, waiting, heard).await;
                        hub.down(keeper, epoch);
                        why.to_string()
                    }
                    Err(why) => why,
                }
            }
            Err(e) => e.to_string(),
        };
        // Once for each reason, however long it lasts.
        if why != said {
            log::error!("log keeper {}: {why}", address.at);
            said = why;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(AGAIN.1);
    }
}

/// Hands over what a keeper says, at once or, for a measurement, so much
/// later: as if it were further away.
struct Heeded {
    hub: Arc<dyn Heard>,
    keeper: usize,
    epoch: u64,
    later: Option<(Duration, std::sync::mpsc::Sender<(Instant, Reply)>)>,
}

impl Heeded {
    fn new(hub: Arc<dyn Heard>, keeper: usize, epoch: u64, delay: Duration) -> Heeded {
        let later = (!delay.is_zero()).then(|| {
            let (send, wait) = std::sync::mpsc::channel::<(Instant, Reply)>();
            let hub = hub.clone();
            std::thread::spawn(move || {
                for (due, reply) in wait {
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    hub.reply(keeper, epoch, reply);
                }
            });
            (delay, send)
        });
        Heeded {
            hub,
            keeper,
            epoch,
            later,
        }
    }

    fn reply(&self, reply: Reply) {
        match &self.later {
            None => self.hub.reply(self.keeper, self.epoch, reply),
            // Its thread ends when this does.
            Some((delay, thread)) => {
                let _ = thread.send((Instant::now() + *delay, reply));
            }
        }
    }
}

/// Send what is queued and hand over what is answered, until something is
/// wrong with the connection: what.
async fn converse(
    stream: Box<dyn Pipe>,
    out: Outbox,
    mut waiting: mpsc::UnboundedReceiver<Request>,
    heard: Heeded,
) -> io::Error {
    let (read, mut write) = tokio::io::split(stream);
    let (asked, answered) = (AtomicU64::new(0), AtomicU64::new(0));
    let sending = async {
        while let Some(first) = waiting.recv().await {
            let mut next = Some(first);
            while let Some(request) = next {
                asked.fetch_add(1, Ordering::Relaxed);
                write.write_all(&request.encode()).await?;
                out.bytes.fetch_sub(request.size(), Ordering::Relaxed);
                next = waiting.try_recv().ok();
            }
            write.flush().await?;
        }
        Ok::<_, io::Error>(())
    };
    let hearing = async {
        let mut read = BufReader::with_capacity(64 << 10, read);
        loop {
            let reply = Reply::decode(&receive(&mut read).await?)?;
            answered.fetch_add(1, Ordering::Relaxed);
            heard.reply(reply);
        }
        #[allow(unreachable_code)]
        Ok::<_, io::Error>(())
    };
    let watching = async {
        let mut before = 0;
        loop {
            tokio::time::sleep(SILENT).await;
            let now = answered.load(Ordering::Relaxed);
            if now == before && asked.load(Ordering::Relaxed) > now {
                return;
            }
            before = now;
            // One nothing is asked of may have gone without a word.
            out.send(Request::Look, 0);
        }
    };
    let ended = tokio::select! {
        ended = sending => ended,
        ended = hearing => ended,
        () = watching => Err(io::Error::new(io::ErrorKind::TimedOut, "it does not answer")),
        () = out.full.notified() => Err(io::Error::other("it is too far behind; it starts again")),
    };
    ended
        .err()
        .unwrap_or_else(|| io::ErrorKind::ConnectionAborted.into())
}
