//! [`prepare`]: do now what a process would otherwise do at its first open
//! and its first commands, before it knows which store it will serve.

use std::io::{self, Read, Write};
use std::sync::Mutex;

use bson::{doc, Document};

use crate::{temporary_dir, Error, Server};

/// Prepare this process to open a store quickly: what a server does once a
/// process, and none of it on any store, is done now rather than by the
/// first [`Server`] and its first client.
///
/// For a process started ahead of need, which waits to be told which store
/// to serve. It serves a small temporary store, sends it the commands
/// drivers open with, and removes it. That takes some hundreds of
/// milliseconds, once: later calls return at once, and a call made while
/// another runs waits for it. It leaves no thread running that it started.
/// It changes nothing a client can see and is never required.
///
/// ```no_run
/// secantus_mdb::prepare()?;
/// // ... wait to be told which store ...
/// let server = secantus_mdb::Server::builder()
///     .storage_path("/data/customer-42")
///     .start()?;
/// # Ok::<(), secantus_mdb::Error>(())
/// ```
pub fn prepare() -> Result<(), Error> {
    static DONE: Mutex<bool> = Mutex::new(false);
    let mut done = DONE.lock().unwrap_or_else(|e| e.into_inner());
    if !*done {
        let before = threads();
        let prepared = prepare_now();
        wait_for_threads(before);
        prepared?;
        // An allocator gives memory back as it is next used, and this process
        // may now sit idle.
        #[cfg(feature = "mimalloc")]
        // SAFETY: a call with no preconditions, from any thread; where
        // mimalloc is not the process's allocator it finds nothing to do.
        unsafe {
            libmimalloc_sys::mi_collect(true)
        };
        *done = true;
    }
    Ok(())
}

/// Call it first in a process made by `fork` from one that is
/// [`prepare`]d and serves nothing: what identifies a process, and the
/// ids it is about to mint, are then this one's own. Do not serve in both
/// without it.
pub fn just_forked() {
    secantus_commands::handshake::just_forked();
}

/// The process's threads, where the system lists them.
fn threads() -> Option<usize> {
    cfg!(target_os = "linux")
        .then(|| std::fs::read_dir("/proc/self/task").ok())
        .flatten()
        .map(|tasks| tasks.count())
}

/// Wait for the threads started here to end, so that a process with one
/// thread before [`prepare`] has one after it: some are not joined and end
/// a moment after the server they belong to. Bounded, since the caller may
/// have started threads of its own meanwhile.
fn wait_for_threads(before: Option<usize>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while threads() > before && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn prepare_now() -> Result<(), Error> {
    let builder = Server::builder().cache_size("32M").preallocate_log(false);
    // A socket no one else can reach where there are Unix sockets.
    #[cfg(unix)]
    let dir = SocketDir(temporary_dir()?);
    #[cfg(unix)]
    let builder = builder.unix_listener(std::os::unix::net::UnixListener::bind(dir.0.join("s"))?);
    let server = builder.start()?;
    #[cfg(unix)]
    let spoken = std::os::unix::net::UnixStream::connect(dir.0.join("s"))
        .and_then(|mut client| converse(&mut client));
    #[cfg(not(unix))]
    let spoken =
        std::net::TcpStream::connect(server.address()).and_then(|mut client| converse(&mut client));
    server.close()?;
    Ok(spoken?)
}

#[cfg(unix)]
struct SocketDir(std::path::PathBuf);

#[cfg(unix)]
impl Drop for SocketDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            eprintln!("secantus-mdb: could not remove {}: {e}", self.0.display());
        }
    }
}

fn converse(client: &mut (impl Read + Write)) -> io::Result<()> {
    let on = |db: &str, mut command: Document| {
        command.insert("$db", db);
        command
    };
    let docs: Vec<Document> = (0..50)
        .map(|i| doc! {"_id": i, "a": i % 7, "b": format!("row {i}"), "c": [i, i + 1]})
        .collect();
    for command in [
        on("admin", doc! {"hello": 1}),
        on("admin", doc! {"ping": 1}),
        on("test", doc! {"insert": "c", "documents": docs}),
        on(
            "test",
            doc! {"createIndexes": "c", "indexes": [{"key": {"a": 1}, "name": "a_1"}]},
        ),
        on("test", doc! {"find": "c", "filter": {"_id": 3}, "limit": 1}),
        on(
            "test",
            doc! {"find": "c", "filter": {"a": {"$gt": 2}, "b": {"$regex": "^row"}},
            "sort": {"b": -1}, "projection": {"b": 1}},
        ),
        on(
            "test",
            doc! {"aggregate": "c", "pipeline": [{"$match": {"a": {"$lt": 5}}},
                {"$group": {"_id": "$a", "n": {"$sum": 1}}}, {"$sort": {"_id": 1}}],
            "cursor": {}},
        ),
        on(
            "test",
            doc! {"update": "c", "updates": [{"q": {"_id": 4}, "u": {"$set": {"b": "x"}}}]},
        ),
        on(
            "test",
            doc! {"delete": "c", "deletes": [{"q": {"_id": 5}, "limit": 1}]},
        ),
        on("test", doc! {"listCollections": 1}),
    ] {
        call(client, &command)?;
    }
    Ok(())
}

/// One command and its reply. A refusal is this module's own mistake, and
/// is reported as one.
fn call(client: &mut (impl Read + Write), command: &Document) -> io::Result<()> {
    let body = secantus_commands::bsondoc::to_vec(command).map_err(io::Error::other)?;
    let mut message = Vec::with_capacity(body.len() + 21);
    // OP_MSG: length, request id, response to, opcode, flags; one body section.
    for n in [(body.len() + 21) as i32, 1, 0, 2013, 0] {
        message.extend(n.to_le_bytes());
    }
    message.push(0);
    message.extend(body);
    client.write_all(&message)?;
    let mut head = [0u8; 21];
    client.read_exact(&mut head)?;
    let length = i32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    let mut body = vec![0u8; usize::try_from(length).unwrap_or(0).saturating_sub(21)];
    client.read_exact(&mut body)?;
    let reply = secantus_commands::bsondoc::from_bytes(&body).map_err(io::Error::other)?;
    match reply.get("ok") {
        Some(bson::Bson::Double(ok)) if *ok == 1.0 && !reply.contains_key("writeErrors") => Ok(()),
        _ => Err(io::Error::other(format!("preparing: {reply}"))),
    }
}
