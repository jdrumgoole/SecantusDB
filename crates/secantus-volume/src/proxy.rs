//! An object store reached through a Unix socket, one volume of it.
//!
//! The process that runs a tenant's database holds no credentials and needs no
//! network: its host keeps the store, and [`serve`]s it that one volume. It
//! may add objects under the volume's own name, replace none, and read what the
//! volume is made of, which is itself and, up to the segment each was branched
//! at, its ancestors. A process taken over by its tenant can therefore reach
//! nothing its tenant could not read already.

use std::io::{self, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::codec::{put_str, put_u32, put_u64, Reader};
use crate::error::{Error, Result};
use crate::store::{Created, ObjectStore};

const CREATE: u8 = 1;
const GET: u8 = 3;
const RANGE: u8 = 4;
const LIST: u8 = 5;

const OK: u8 = 0;
/// `Exists` of a create, and no object of a get.
const OTHER: u8 = 1;
const NOT_FOUND: u8 = 2;
const FAILED: u8 = 3;

/// The longest message either side accepts: an object, and room for its name.
const LONGEST: usize = 256 << 20;

fn send(to: &mut UnixStream, kind: u8, body: &[&[u8]]) -> io::Result<()> {
    let len: usize = body.iter().map(|b| b.len()).sum();
    let mut head = vec![kind];
    put_u32(&mut head, len as u32);
    // One write for a small message, which most are.
    if len < 16 << 10 {
        for part in body {
            head.extend_from_slice(part);
        }
        return to.write_all(&head);
    }
    to.write_all(&head)?;
    for part in body {
        to.write_all(part)?;
    }
    Ok(())
}

/// The next message, or `None` if the other side has closed.
fn receive(from: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0; 5];
    match from.read_exact(&mut head[..1]) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        other => other?,
    }
    from.read_exact(&mut head[1..])?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > LONGEST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a message too long",
        ));
    }
    let mut body = vec![0; len];
    from.read_exact(&mut body)?;
    Ok(Some((head[0], body)))
}

/// What one volume's process may touch.
struct Scope {
    store: Arc<dyn ObjectStore>,
    volume: String,
    /// The ancestors known so far, each up to a segment: from every `meta`
    /// that has passed, and all of them once one was asked for that had not
    /// ([`Self::ancestry`]).
    ancestors: Mutex<Vec<(String, u64)>>,
}

impl Scope {
    fn refused(&self, key: &str) -> Error {
        Error::NotFound(format!("{key} is not part of volume {}", self.volume))
    }

    /// The part of `key` after the volume's name, if it may be written.
    fn writable(&self, key: &str) -> Result<()> {
        match key
            .strip_prefix(self.volume.as_str())
            .and_then(|k| k.strip_prefix('/'))
        {
            // A number and nothing else: what is put together of several
            // segments, and what marks a volume, is the host's to write.
            Some(rest)
                if rest
                    .strip_prefix("seg/")
                    .or_else(|| rest.strip_prefix("idx/"))
                    .is_some_and(numbered) =>
            {
                Ok(())
            }
            _ => Err(self.refused(key)),
        }
    }

    fn readable(&self, key: &str) -> Result<()> {
        let refused = || self.refused(key);
        let (volume, rest) = key.split_once('/').ok_or_else(refused)?;
        if !plain(rest) {
            return Err(refused());
        }
        if volume == self.volume {
            return Ok(());
        }
        let upto = self.ancestor(volume)?.ok_or_else(refused)?;
        let number = |hex: &str| u64::from_str_radix(hex, 16).map_err(|_| refused());
        let fine = match rest.split_once('/') {
            None => rest == "meta",
            Some(("seg", n)) => number(n)? <= upto,
            Some(("idx", n)) => u64::MAX - number(n)? <= upto,
            _ => false,
        };
        if fine {
            Ok(())
        } else {
            Err(refused())
        }
    }

    /// Up to which segment `volume` is an ancestor, or `None` if it is not.
    fn ancestor(&self, volume: &str) -> Result<Option<u64>> {
        let known = || {
            let ancestors = self
                .ancestors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut all = ancestors.iter().filter(|(name, _)| name == volume);
            let first = all.next()?.1;
            Some(all.map(|(_, upto)| *upto).fold(first, u64::max))
        };
        if let Some(upto) = known() {
            return Ok(Some(upto));
        }
        self.ancestry()?;
        Ok(known())
    }

    /// Read every ancestor's name. The process need not have asked for any
    /// `meta`: a volume with an index of its own is read from that, which
    /// names segments and indexes of the ancestors.
    fn ancestry(&self) -> Result<()> {
        let mut volume = self.volume.clone();
        let mut seen = Vec::new();
        while !seen.contains(&volume) {
            let key = format!("{volume}/meta");
            let Some(meta) = self.store.get(&key)? else {
                break;
            };
            self.learn(&key, &meta);
            seen.push(volume);
            let Some((parent, _)) = parent(&meta) else {
                break;
            };
            volume = parent;
        }
        Ok(())
    }

    /// A volume's `meta` names the next ancestor.
    fn learn(&self, key: &str, meta: &[u8]) {
        if !key.ends_with("/meta") {
            return;
        }
        if let Some(entry) = parent(meta) {
            // Seen through a branch, a volume goes no further than the branch.
            let mut ancestors = self
                .ancestors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !ancestors.contains(&entry) {
                ancestors.push(entry);
            }
        }
    }

    fn answer(&self, kind: u8, body: &[u8]) -> Result<(u8, Vec<u8>)> {
        let mut r = Reader::new(body, "a request");
        let key = r.str()?;
        Ok(match kind {
            CREATE => {
                self.writable(&key)?;
                match self.store.create(&key, r.rest())? {
                    Created::Yes => (OK, Vec::new()),
                    Created::Exists => (OTHER, Vec::new()),
                }
            }
            GET => {
                self.readable(&key)?;
                match self.store.get(&key)? {
                    Some(bytes) => {
                        self.learn(&key, &bytes);
                        (OK, bytes)
                    }
                    None => (OTHER, Vec::new()),
                }
            }
            RANGE => {
                self.readable(&key)?;
                let (offset, len) = (r.u64()?, r.u32()? as usize);
                if len > LONGEST {
                    return Err(Error::Store("a range too long".into()));
                }
                (OK, self.store.get_range(&key, offset, len)?)
            }
            LIST => {
                let limit = r.u32()?.min(1000) as usize;
                let after = r.str()?;
                let inside = match key.split_once('/') {
                    Some((volume, "seg/" | "idx/")) => {
                        volume == self.volume || self.ancestor(volume)?.is_some()
                    }
                    _ => false,
                };
                if !inside {
                    return Err(self.refused(&key));
                }
                let after = (!after.is_empty()).then_some(after.as_str());
                let mut out = Vec::new();
                // An ancestor's later segments are only names, and numbers
                // tell nothing; reading them is refused.
                for name in self.store.list(&key, after, limit)? {
                    put_str(&mut out, &name);
                }
                (OK, out)
            }
            _ => return Err(Error::Store("an unknown request".into())),
        })
    }

    fn converse(&self, mut stream: UnixStream) -> io::Result<()> {
        let mut requests = BufReader::with_capacity(16 << 10, stream.try_clone()?);
        while let Some((kind, body)) = receive(&mut requests)? {
            match self.answer(kind, &body) {
                Ok((status, out)) => send(&mut stream, status, &[&out])?,
                Err(Error::NotFound(m)) => send(&mut stream, NOT_FOUND, &[m.as_bytes()])?,
                Err(e) => send(&mut stream, FAILED, &[e.to_string().as_bytes()])?,
            }
        }
        Ok(())
    }
}

/// The parent a volume's `meta` names, and the segment it was branched at.
fn parent(meta: &[u8]) -> Option<(String, u64)> {
    let text = String::from_utf8_lossy(meta);
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
    };
    Some((field("parent")?.to_string(), field("at")?.parse().ok()?))
}

/// A number as this crate writes one in a key.
fn numbered(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A key this crate could have made: no part that a file system reads as
/// another directory.
fn plain(rest: &str) -> bool {
    rest.split('/').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Serve `volume` of `store` to whoever connects to `listener`, until the
/// returned guard is dropped. Connections already made go on until their
/// client closes them.
pub fn serve(listener: UnixListener, store: Arc<dyn ObjectStore>, volume: &str) -> Serving {
    let scope = Arc::new(Scope {
        store,
        volume: volume.to_string(),
        ancestors: Mutex::new(Vec::new()),
    });
    let path = listener
        .local_addr()
        .ok()
        .and_then(|a| a.as_pathname().map(Path::to_path_buf));
    let connections = Arc::new(Connections::default());
    let ours = connections.clone();
    let spawned = std::thread::Builder::new()
        .name("volume-proxy".into())
        .stack_size(128 << 10)
        .spawn(move || {
            for stream in listener.incoming() {
                if ours.now().stopped {
                    return;
                }
                let stream = match stream {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("secantus-volume: accepting: {e}");
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        continue;
                    }
                };
                let Some(connected) = ours.enter() else {
                    return;
                };
                let scope = scope.clone();
                let spawned = std::thread::Builder::new()
                    .name("volume-proxy".into())
                    .stack_size(256 << 10)
                    .spawn(move || {
                        let _connected = connected;
                        if let Err(e) = scope.converse(stream) {
                            eprintln!("secantus-volume: serving {}: {e}", scope.volume);
                        }
                    });
                if let Err(e) = spawned {
                    eprintln!("secantus-volume: a thread for a connection: {e}");
                }
            }
        });
    if let Err(e) = &spawned {
        eprintln!("secantus-volume: a thread to serve {volume}: {e}");
    }
    Serving { path, connections }
}

/// The connections a [`Serving`] has open.
#[derive(Default)]
struct Connections {
    state: Mutex<Open>,
    changed: std::sync::Condvar,
}

#[derive(Default)]
struct Open {
    stopped: bool,
    count: usize,
}

impl Connections {
    fn now(&self) -> std::sync::MutexGuard<'_, Open> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count one more, unless no more are taken.
    fn enter(self: &Arc<Self>) -> Option<Connected> {
        let mut open = self.now();
        if open.stopped {
            return None;
        }
        open.count += 1;
        Some(Connected(self.clone()))
    }
}

/// One open connection, until it is dropped.
struct Connected(Arc<Connections>);

impl Drop for Connected {
    fn drop(&mut self) {
        self.0.now().count -= 1;
        self.0.changed.notify_all();
    }
}

/// Stops accepting when dropped.
pub struct Serving {
    path: Option<PathBuf>,
    connections: Arc<Connections>,
}

impl Serving {
    /// Stop accepting and wait for the connections there are to end, once the
    /// process that made them has. What it had asked for last may still be on
    /// its way to the store until then: a segment that arrived after its
    /// volume was deleted would be there for ever.
    pub fn finish(self) {
        let connections = self.connections.clone();
        drop(self);
        let mut open = connections.now();
        while open.count > 0 {
            open = connections
                .changed
                .wait(open)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.connections.now().stopped = true;
        if let Some(path) = &self.path {
            // Wakes the accept, which then sees the flag.
            let _ = UnixStream::connect(path);
        }
    }
}

/// The other side: the store as the served process sees it.
pub struct SocketStore {
    path: PathBuf,
    idle: Mutex<Vec<UnixStream>>,
}

impl SocketStore {
    pub fn new(path: impl Into<PathBuf>) -> SocketStore {
        SocketStore {
            path: path.into(),
            idle: Mutex::new(Vec::new()),
        }
    }

    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<UnixStream>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ask(&self, kind: u8, key: &str, rest: &[u8]) -> Result<(u8, Vec<u8>)> {
        let mut head = Vec::with_capacity(key.len() + 2);
        put_str(&mut head, key);
        let failed = |e: io::Error| Error::Store(format!("{}: {e}", self.path.display()));
        let held = self.idle().pop();
        let mut stream = match held {
            Some(s) => s,
            None => UnixStream::connect(&self.path).map_err(failed)?,
        };
        send(&mut stream, kind, &[&head, rest]).map_err(failed)?;
        let (status, body) = receive(&mut stream)
            .map_err(failed)?
            .ok_or_else(|| Error::Store("the store's socket closed".into()))?;
        self.idle().push(stream);
        let text = || String::from_utf8_lossy(&body).into_owned();
        match status {
            OK | OTHER => Ok((status, body)),
            NOT_FOUND => Err(Error::NotFound(text())),
            _ => Err(Error::Store(text())),
        }
    }
}

impl ObjectStore for SocketStore {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        Ok(match self.ask(CREATE, key, data)?.0 {
            OK => Created::Yes,
            _ => Created::Exists,
        })
    }
    /// What a volume has written it never replaces, and its process may not.
    fn put(&self, key: &str, _: &[u8]) -> Result<()> {
        Err(Error::Store(format!(
            "{key}: not replaced through a socket"
        )))
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let (status, body) = self.ask(GET, key, &[])?;
        Ok((status == OK).then_some(body))
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut rest = Vec::with_capacity(12);
        put_u64(&mut rest, offset);
        put_u32(&mut rest, len as u32);
        Ok(self.ask(RANGE, key, &rest)?.1)
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        let mut rest = Vec::new();
        put_u32(&mut rest, limit as u32);
        put_str(&mut rest, after.unwrap_or(""));
        let (_, body) = self.ask(LIST, prefix, &rest)?;
        let mut r = Reader::new(&body, "a listing");
        let mut out = Vec::new();
        while !r.is_empty() {
            out.push(r.str()?);
        }
        Ok(out)
    }
    /// A volume in use deletes nothing; what cleans it up has the store.
    fn delete(&self, key: &str) -> Result<()> {
        Err(Error::Store(format!("{key}: not deleted through a socket")))
    }
}
