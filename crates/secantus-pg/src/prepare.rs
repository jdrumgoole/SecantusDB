//! [`prepare`]: do now what a process would otherwise do at its first open
//! and its first statements, before it knows which store it will serve.
//!
//! About two thirds of what the first server of a process costs has nothing
//! to do with its store: PostgreSQL's own catalogs (some 10,000 rows of
//! `pg_proc`, `pg_type`, `pg_operator` ...) are parsed, indexed and laid out
//! once a process, and the planner's tables, regular expressions and code
//! pages are faulted in by the first statements that use them.
//!
//! It is all behind some eighty `OnceLock`s in two crates, each filled by the
//! code that needs it. Naming them here would be a second list to keep, and
//! one that goes stale silently; so this does what a client would. It serves
//! a small temporary store over a socket of its own, sends it the statements
//! clients open with, and removes it. Nothing of that store is seen by any
//! later one: the state a server keeps per store is keyed by the store.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

use crate::embedded::{temporary_dir, Error, DEFAULT_DATABASE};
use crate::server::{bind_with, open_storage_with, ServerOptions, StoreOptions};
use crate::DatabaseRegistry;

/// What drivers and tools send as they connect, and one statement for each
/// part of the planner and executor most statements go through. Not a listing
/// of `pg_class` or `information_schema`: the first one a process answers is
/// slow (150 to 300 ms), but what it keeps is 40 MB more in every process
/// prepared, and most never run one.
const STATEMENTS: &[&str] = &[
    "SELECT 1",
    "SELECT version(), current_schema(), current_user, now()",
    "SHOW transaction_isolation",
    "SET client_encoding = 'UTF8'",
    "CREATE TABLE prepared (id serial PRIMARY KEY, a int, b text NOT NULL DEFAULT 'x', \
     c numeric, d timestamptz DEFAULT now(), e jsonb, f uuid, g text[])",
    "CREATE INDEX prepared_a ON prepared (a)",
    "INSERT INTO prepared (a, b, c, e, g) SELECT i, 'row ' || i, i * 1.5, \
     jsonb_build_object('i', i), ARRAY['x', 'y'] FROM generate_series(1, 50) i",
    "SELECT count(*) FROM prepared",
    "SELECT * FROM prepared WHERE id = 7",
    "SELECT a, b FROM prepared WHERE a BETWEEN 3 AND 9 ORDER BY a DESC LIMIT 5",
    "SELECT a % 3 AS k, sum(c), max(d), string_agg(b, ',' ORDER BY b) FROM prepared \
     GROUP BY 1 HAVING count(*) > 1 ORDER BY 1",
    "SELECT p.b, q.b FROM prepared p JOIN prepared q ON p.id = q.a \
     WHERE p.e ->> 'i' LIKE '1%' AND EXISTS (SELECT 1 FROM prepared r WHERE r.id = p.a)",
    "WITH w AS (SELECT a, row_number() OVER (ORDER BY id) n FROM prepared) \
     SELECT CASE WHEN n > 3 THEN 'a' ELSE lower('B') END, coalesce(a, 0) FROM w LIMIT 3",
    "UPDATE prepared SET b = upper(b), c = c + 1 WHERE id = 3 RETURNING *",
    "DELETE FROM prepared WHERE id = 4",
    "INSERT INTO prepared (id, a) VALUES (3, 1) ON CONFLICT (id) DO UPDATE SET a = excluded.a",
    "BEGIN",
    "INSERT INTO prepared (a) VALUES (1)",
    "SAVEPOINT s",
    "ROLLBACK TO s",
    "COMMIT",
    // psycopg's lookup of a type by name.
    "SELECT typname AS name, t.oid AS oid, typarray AS array_oid, t.oid::regtype::text AS regtype, \
     typdelim AS delimiter FROM pg_type t WHERE t.oid = to_regtype('jsonb') ORDER BY t.oid",
];

/// Prepare this process to open a store quickly. Everything a server does
/// once a process, and none of it on any store, is done now rather than by
/// the first [`crate::PgServer`] (or [`crate::bind`]) and its first client.
///
/// For a process started ahead of need, which waits to be told which store
/// to serve. It serves a small store in the system's temporary directory,
/// sends it the statements clients open with, and removes it. That takes
/// some hundreds of milliseconds, once: later calls return at once, and a
/// call made while another runs waits for it. It leaves no thread
/// running that it started. It changes nothing a client can see and is never
/// required.
///
/// ```no_run
/// secantus_pg::prepare()?;
/// // ... wait to be told which store ...
/// let server = secantus_pg::PgServer::builder()
///     .storage_path("/data/customer-42")
///     .start()?;
/// # Ok::<(), secantus_pg::Error>(())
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
        // may now sit idle: without this it holds 100 MB nothing refers to.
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
    secantus_core::oid::just_forked();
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
        crate::portal_stream::end_idle_readers();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn prepare_now() -> Result<(), Error> {
    let dir = TempDir(temporary_dir()?);
    let store = dir.0.join("store");
    std::fs::create_dir(&store)?;
    let home = store
        .to_str()
        .ok_or_else(|| Error::Config(format!("{} is not UTF-8", store.display())))?;
    let options = StoreOptions::default()
        .cache_size("32M")
        .preallocate_log(false);
    let storage =
        open_storage_with(home, &options).map_err(|e| Error::Storage(format!("{e:?}")))?;
    let databases = Arc::new(DatabaseRegistry::new(DEFAULT_DATABASE, Vec::new()));
    let options = ServerOptions {
        preparing: true,
        ..ServerOptions::default()
    };
    // A socket no one else can reach where there are Unix sockets.
    #[cfg(unix)]
    let options = options.unix_listener(Arc::new(std::os::unix::net::UnixListener::bind(
        dir.0.join("s"),
    )?));
    let server = bind_with("127.0.0.1:0", storage, databases, &options)?;
    // State kept per store is keyed by the store's address, and what a
    // stopped server leaves behind is dropped when the address is used
    // again. Holding this one's address keeps it from being used again.
    std::mem::forget(server.storage_weak());
    #[cfg(unix)]
    let spoken = std::os::unix::net::UnixStream::connect(dir.0.join("s"))
        .and_then(|mut client| converse(&mut client));
    #[cfg(not(unix))]
    let spoken =
        std::net::TcpStream::connect(server.address()).and_then(|mut client| converse(&mut client));
    server.close().map_err(Error::Close)?;
    Ok(spoken?)
}

/// Removed when dropped, which is after the server in it has closed.
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            eprintln!("secantus-pg: could not remove {}: {e}", self.0.display());
        }
    }
}

/// Log in and run [`STATEMENTS`], each by the simple protocol and, for one
/// that reads, by the extended one, as drivers send them.
fn converse(client: &mut (impl Read + Write)) -> io::Result<()> {
    let mut hello = 196_608u32.to_be_bytes().to_vec();
    hello.extend(b"user\0");
    hello.extend(crate::bootstrap_name().as_bytes());
    hello.extend(b"\0database\0postgres\0\0");
    client.write_all(&((hello.len() + 4) as u32).to_be_bytes())?;
    client.write_all(&hello)?;
    until_ready(client, "the login")?;
    for sql in STATEMENTS {
        let text = [sql.as_bytes(), b"\0"].concat();
        client.write_all(&message(b'Q', &text))?;
        until_ready(client, sql)?;
        if sql.starts_with("SELECT") {
            let parse = [b"\0".as_slice(), &text, &[0, 0]].concat();
            // The unnamed portal: no parameters, every column in binary.
            let bind = [0, 0, 0, 0, 0, 0, 0, 1, 0, 1];
            let request = [
                message(b'P', &parse),
                message(b'B', &bind),
                message(b'D', b"P\0"),
                message(b'E', &[0, 0, 0, 0, 0]),
                message(b'S', b""),
            ]
            .concat();
            client.write_all(&request)?;
            until_ready(client, sql)?;
        }
    }
    client.write_all(&message(b'X', b""))
}

fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend(((body.len() + 4) as u32).to_be_bytes());
    out.extend(body);
    out
}

/// Read messages to the next ReadyForQuery. An error is this module's own
/// mistake, and is reported as one.
fn until_ready(client: &mut impl Read, what: &str) -> io::Result<()> {
    let mut refused = None;
    loop {
        let mut head = [0u8; 5];
        client.read_exact(&mut head)?;
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut body = vec![0u8; len.saturating_sub(4)];
        client.read_exact(&mut body)?;
        match head[0] {
            b'E' => refused = Some(String::from_utf8_lossy(&body).replace('\0', " ")),
            b'Z' => break,
            _ => {}
        }
    }
    match refused {
        None => Ok(()),
        Some(e) => Err(io::Error::other(format!("preparing with {what:?}: {e}"))),
    }
}
