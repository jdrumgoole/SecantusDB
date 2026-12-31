//! A keeper on the network: `secantusd-cloud keeper`.

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

use super::disk::Disk;
use super::link::{greeted, receive, Pipe, Token, GREETING};
use super::wire::{hex, KeeperId, Reply, Request};
use crate::config::TlsFiles;
use crate::gateway::next_connection;
use crate::locked;
use crate::net::Tls;

/// Requests that may wait for the disk, and how much of them goes to it at once.
const WAITING: usize = 1024;
const AT_ONCE: usize = 16 << 20;
/// Connections at once that have not proved anything yet. One more ends the
/// oldest: a gateway proves itself in a round trip or two, and whoever says
/// nothing must not keep it out.
const STRANGERS: usize = 64;

#[derive(Debug)]
pub struct Config {
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    pub token: Token,
    pub tls: Option<TlsFiles>,
}

/// A request, and where its reply goes.
type Asked = (Request, mpsc::UnboundedSender<Vec<u8>>);

pub struct Keeper {
    pub address: SocketAddr,
    pub id: KeeperId,
    failed: oneshot::Receiver<io::Error>,
}

impl Keeper {
    pub async fn start(config: Config) -> io::Result<Keeper> {
        let disk = Disk::open(&config.data_dir)?;
        let id = disk.id();
        let tls = config.tls.as_ref().map(Tls::load).transpose()?;
        let listener = TcpListener::bind(config.listen)
            .await
            .map_err(|e| io::Error::other(format!("the listener {}: {e}", config.listen)))?;
        let address = listener.local_addr()?;
        let (ask, asked) = mpsc::channel(WAITING);
        let (fail, failed) = oneshot::channel();
        std::thread::Builder::new()
            .name("keeper-disk".into())
            .spawn(move || {
                if let Err(e) = work(disk, asked) {
                    // The receiver is held as long as the keeper is.
                    let _ = fail.send(e);
                }
            })?;
        log::info!("log keeper {} at {address}", hex(&id));
        tokio::spawn(async move {
            let strangers: Arc<Mutex<BTreeMap<u64, AbortHandle>>> = Arc::default();
            let mut n = 0;
            loop {
                n += 1;
                let stream = next_connection(&listener).await;
                let (tls, token, ask) = (tls.clone(), config.token.clone(), ask.clone());
                // It leaves them once this lets go.
                let mut all = locked(&strangers);
                if all.len() >= STRANGERS {
                    if let Some((_, oldest)) = all.pop_first() {
                        oldest.abort();
                    }
                }
                let others = strangers.clone();
                let task = tokio::spawn(async move {
                    let peer = stream.peer_addr();
                    let known = tokio::time::timeout(GREETING, known(stream, tls, &token, &id));
                    let known = known
                        .await
                        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
                    if locked(&others).remove(&n).is_none() {
                        // It was the oldest, and is being ended.
                        return;
                    }
                    let ended = match known {
                        Ok(stream) => serve(stream, ask).await,
                        Err(e) => Err(e),
                    };
                    if let Err(e) = ended {
                        log::info!("a gateway at {peer:?}: {e}");
                    }
                });
                all.insert(n, task.abort_handle());
            }
        });
        Ok(Keeper {
            address,
            id,
            failed,
        })
    }

    /// Returns when the disk fails: nothing this process says from then on
    /// could be relied on.
    pub async fn failed(self) -> io::Error {
        self.failed
            .await
            .unwrap_or_else(|_| io::Error::other("the thread that writes the log has ended"))
    }
}

async fn known(
    stream: TcpStream,
    tls: Option<Tls>,
    token: &Token,
    id: &KeeperId,
) -> io::Result<Box<dyn Pipe>> {
    stream.set_nodelay(true)?;
    let mut stream: Box<dyn Pipe> = match tls {
        None => Box::new(stream),
        Some(tls) => Box::new(tls.accept(stream).await?),
    };
    greeted(&mut *stream, token, id).await?;
    Ok(stream)
}

async fn serve(stream: Box<dyn Pipe>, ask: mpsc::Sender<Asked>) -> io::Result<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::with_capacity(64 << 10, read);
    let (reply, mut replies) = mpsc::unbounded_channel::<Vec<u8>>();
    let hearing = async {
        loop {
            let body = match receive(&mut read).await {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                body => body?,
            };
            let request = Request::decode(&body)?;
            if ask.send((request, reply.clone())).await.is_err() {
                return Ok(());
            }
        }
    };
    let answering = async {
        while let Some(first) = replies.recv().await {
            let mut next = Some(first);
            while let Some(bytes) = next {
                write.write_all(&bytes).await?;
                next = replies.try_recv().ok();
            }
            write.flush().await?;
        }
        Ok(())
    };
    tokio::select! {
        ended = hearing => ended,
        ended = answering => ended,
    }
}

/// Everything asked meanwhile goes to the disk together, and is answered once
/// it is there.
fn work(mut disk: Disk, mut asked: mpsc::Receiver<Asked>) -> io::Result<()> {
    while let Some(first) = asked.blocking_recv() {
        let mut replies = Vec::new();
        let mut bytes = 0;
        let mut next = Some(first);
        while let Some((request, to)) = next {
            bytes += request.size();
            let reply: Reply = disk.handle(&request)?;
            replies.push((reply, to));
            next = (bytes < AT_ONCE && replies.len() < WAITING)
                .then(|| asked.try_recv().ok())
                .flatten();
        }
        disk.commit()?;
        for (reply, to) in replies {
            // Whoever asked may have gone.
            let _ = to.send(reply.encode());
        }
    }
    Ok(())
}
