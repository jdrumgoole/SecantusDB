//! A worker for the gateway's tests: the control protocol of
//! `tasks/plan-agent-cloud.md` in front of a real, released database server.
//! The real workers (`crates/secantus-volume` under each server) are built
//! elsewhere; nothing here stands in for the database.
//!
//! `open` runs `secantusd-mdb` or `secantusd-pg` on a directory of the store
//! and gives it the Unix socket the gateway asked for. `secantusd-mdb` has a
//! socket of its own, so `listen` is a link to it and nothing is relayed;
//! `secantusd-pg` has only TCP, so each connection is copied by two threads.
//!
//! `STANDIN_SERVER` names the server's program, `STANDIN_ENGINE` is `mongodb`
//! or `postgresql`. `STANDIN_OPEN_FAILS=<volume>` refuses to open that one.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::FromRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bson::{doc, Document};
use secantus_wire as wire;
use serde_json::{json, Value};

struct Open {
    child: Child,
    socket: PathBuf,
    /// Set before the server is asked to stop: its exit is then no crash.
    stopping: Arc<AtomicBool>,
}

fn main() {
    // SAFETY: the gateway put the control socket at 3 and nothing else here
    // has opened a file yet.
    let control = unsafe { UnixStream::from_raw_fd(3) };
    let mut out = control.try_clone().expect("the control socket");
    let mongodb = std::env::var("STANDIN_ENGINE").as_deref() == Ok("mongodb");
    let mut open: Option<Open> = None;
    for line in BufReader::new(control).lines() {
        let Ok(line) = line else { break };
        let request: Value = serde_json::from_str(&line).expect("a JSON object a line");
        let started = Instant::now();
        let mut exit = false;
        let reply = match request["op"].as_str() {
            Some("open") => match start(&request, mongodb) {
                Ok(opened) => {
                    open = Some(opened);
                    json!({"ok": true, "ms": started.elapsed().as_secs_f64() * 1e3})
                }
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            },
            Some("status") => match status(open.as_ref(), mongodb) {
                Ok(status) => status,
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            },
            Some("sleep") => {
                exit = true;
                match open.take().map(stop) {
                    None | Some(Ok(())) => json!({"ok": true, "head": 0}),
                    Some(Err(e)) => json!({"ok": false, "error": e.to_string(), "fenced": false}),
                }
            }
            _ => json!({"ok": false, "error": format!("no op in {line}")}),
        };
        writeln!(out, "{reply}").expect("the gateway reads its replies");
        if exit {
            return;
        }
    }
    if let Some(open) = open {
        stop(open).expect("the server stops cleanly");
    }
}

fn start(request: &Value, mongodb: bool) -> io::Result<Open> {
    let text = |name: &str| {
        request[name]
            .as_str()
            .ok_or_else(|| io::Error::other(format!("open without {name}")))
    };
    let volume = text("volume")?;
    if std::env::var("STANDIN_OPEN_FAILS").as_deref() == Ok(volume) {
        return Err(io::Error::other("the store at /secret/place is broken"));
    }
    let store = text("store")?
        .strip_prefix("file://")
        .ok_or_else(|| io::Error::other("only file:// stores"))?;
    let listen = Path::new(text("listen")?);
    let home = Path::new(store).join(volume);
    std::fs::create_dir_all(&home)?;
    let program = std::env::var("STANDIN_SERVER").map_err(io::Error::other)?;
    let mut command = Command::new(program);
    let sockets = listen.parent().expect("a file in a directory");
    if mongodb {
        command
            .args(["--port", "0", "--log-level", "WARNING", "--storage-path"])
            .arg(&home)
            .arg("--cache-size")
            .arg(format!("{}M", request["cache_mb"]))
            .arg("--unixSocketPrefix")
            .arg(sockets);
    } else {
        command
            .arg(&home)
            .args(["127.0.0.1:0", "--trust-unknown-users"]);
    }
    // SAFETY: `prctl` is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            // Killing the worker kills the store with it.
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    // "secantusd-mdb listening on 127.0.0.1:40123 ..."
    let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
    let port: u16 = loop {
        let line = lines
            .next()
            .ok_or_else(|| io::Error::other("the server exited before it listened"))??;
        let found = line
            .split_once("listening on 127.0.0.1:")
            .and_then(|(_, rest)| rest.split_whitespace().next()?.parse().ok());
        if let Some(port) = found {
            break port;
        }
    };
    // Whatever else it prints is dropped, and the pipe never fills. The end of
    // it is the server's end: unasked, that is the worker's too, as it would
    // be with the store in this process.
    let stopping = Arc::new(AtomicBool::new(false));
    let asked = stopping.clone();
    std::thread::spawn(move || {
        for _ in lines {}
        if !asked.load(Ordering::SeqCst) {
            std::process::exit(3);
        }
    });
    if mongodb {
        let own = sockets.join(format!("mongodb-{port}.sock"));
        std::os::unix::fs::symlink(own, listen)?;
    } else {
        let listener = UnixListener::bind(listen)?;
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.expect("the listener");
                match TcpStream::connect(("127.0.0.1", port)) {
                    Ok(server) => join(client, server).expect("two sockets copied"),
                    // It has stopped: the client sees its connection close.
                    Err(_) => drop(client),
                }
            }
        });
    }
    Ok(Open {
        child,
        socket: listen.to_owned(),
        stopping,
    })
}

fn join(client: UnixStream, server: TcpStream) -> io::Result<()> {
    server.set_nodelay(true)?;
    let (client2, server2) = (client.try_clone()?, server.try_clone()?);
    std::thread::spawn(move || {
        let _ = copy(&client, &server);
        let _ = server.shutdown(Shutdown::Write);
    });
    std::thread::spawn(move || {
        let _ = copy(&server2, &client2);
        let _ = client2.shutdown(Shutdown::Both);
    });
    Ok(())
}

fn copy(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buf = [0; 16 * 1024];
    loop {
        match from.read(&mut buf)? {
            0 => return Ok(()),
            n => to.write_all(&buf[..n])?,
        }
    }
}

fn status(open: Option<&Open>, mongodb: bool) -> io::Result<Value> {
    let (mut cursors, mut transactions, mut connections) = (0, 0, 0);
    if let (Some(open), true) = (open, mongodb) {
        let status = server_status(&open.socket)?;
        let number = |path: &[&str]| {
            let mut at = Some(&status);
            let (last, dirs) = path.split_last().expect("a path");
            for dir in dirs {
                at = at.and_then(|d| d.get_document(dir).ok());
            }
            at.and_then(|d| d.get(last))
                .and_then(|v| v.as_i64().or(v.as_i32().map(i64::from)))
                .ok_or_else(|| io::Error::other(format!("serverStatus has no {path:?}")))
        };
        cursors = number(&["metrics", "cursor", "open", "total"])?;
        transactions = number(&["transactions", "currentOpen"])?;
        // This one is asking.
        connections = number(&["connections", "current"])? - 1;
    }
    // A PostgreSQL session with a cursor or a transaction open is one whose
    // last ReadyForQuery said so, which the gateway sees.
    Ok(
        json!({"ok": true, "connections": connections, "cursors": cursors,
              "transactions": transactions, "idle_ms": 0}),
    )
}

fn server_status(socket: &Path) -> io::Result<Document> {
    let mut stream = UnixStream::connect(socket)?;
    let body = bson::to_vec(&doc! {"serverStatus": 1, "$db": "admin"}).map_err(io::Error::other)?;
    stream.write_all(&wire::build_op_msg_reply(0, 1, &body, 0))?;
    let mut head = [0; wire::HEADER_SIZE];
    stream.read_exact(&mut head)?;
    let header = wire::Header::unpack(&head).map_err(|e| io::Error::other(format!("{e:?}")))?;
    let mut rest = vec![0; header.message_length as usize - head.len()];
    stream.read_exact(&mut rest)?;
    bson::from_slice(&rest[5..]).map_err(io::Error::other)
}

fn stop(mut open: Open) -> io::Result<()> {
    open.stopping.store(true, Ordering::SeqCst);
    let pid = open.child.id().to_string();
    let killed = Command::new("kill").arg(&pid).status()?;
    if !killed.success() {
        return Err(io::Error::other(format!("kill {pid}: {killed}")));
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(status) = open.child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!("the server exited with {status}")))
            };
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    open.child.kill()?;
    Err(io::Error::other("the server did not stop in 30 s"))
}
