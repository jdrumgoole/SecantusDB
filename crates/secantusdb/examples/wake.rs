//! Times a wake as a service that starts processes ahead of need sees it:
//! from "open this store" to the first correct reply, then the clean close.
//!
//! `wake [--prepare] [--unix] [--no-preallocate] [--repeat=<n>] <store> <db>
//! <collection>` prints one JSON
//! line: milliseconds from the open to the server being up (`open`), to the
//! reply to `hello` (`ready`) and to a `find` that answers a document of
//! `<collection>` (`first`); then the clean close; then the process's
//! proportional memory before and after the wake.
//!
//! `--prepare` calls [`secantus_mdb::prepare`] first, untimed. `--unix`
//! serves a Unix socket made before the open instead of a TCP port.
//! `--no-preallocate` turns off the log's preallocation.
//! `--repeat` wakes the store that many times, a line each, for a profiler.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use bson::{doc, Document};

// The daemon's allocator, so that the memory reported is a daemon's.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn pss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/smaps_rollup")
        .unwrap_or_default()
        .lines()
        .find_map(|l| {
            let kb = l.strip_prefix("Pss:")?.trim().strip_suffix(" kB")?;
            kb.trim().parse::<f64>().ok()
        })
        .unwrap_or(0.0)
        / 1024.0
}

fn call(s: &mut (impl Read + Write), command: Document) -> Document {
    let body = bson::to_vec(&command).unwrap();
    let mut m = Vec::new();
    for n in [(21 + body.len()) as i32, 1, 0, 2013, 0] {
        m.extend(n.to_le_bytes());
    }
    m.push(0);
    m.extend(body);
    s.write_all(&m).unwrap();
    let mut len = [0u8; 4];
    s.read_exact(&mut len).expect("reply");
    let mut reply = vec![0u8; i32::from_le_bytes(len) as usize - 4];
    s.read_exact(&mut reply).unwrap();
    bson::from_slice(&reply[17..]).unwrap()
}

/// Say hello, find a document, and time both from `t0`.
fn converse(s: &mut (impl Read + Write), t0: Instant, db: &str, coll: &str) -> [Duration; 2] {
    call(s, doc! {"hello": 1, "$db": "admin"});
    let ready = t0.elapsed();
    let reply = call(s, doc! {"find": coll, "limit": 1, "$db": db});
    let first = t0.elapsed();
    let cursor = reply.get_document("cursor").expect("a cursor");
    assert_eq!(cursor.get_array("firstBatch").unwrap().len(), 1, "{reply}");
    [ready, first]
}

fn main() {
    let (flags, rest): (Vec<String>, Vec<String>) =
        std::env::args().skip(1).partition(|a| a.starts_with("--"));
    let on = |flag: &str| flags.iter().any(|f| f == flag);
    let [store, db, coll] = rest.as_slice() else {
        panic!("usage: wake [--prepare] [--unix] [--no-preallocate] [--repeat=<n>] <store> <db> <collection>");
    };
    if on("--prepare") {
        secantus_mdb::prepare().expect("prepare");
    }
    let times = flags
        .iter()
        .find_map(|f| f.strip_prefix("--repeat=")?.parse().ok())
        .unwrap_or(1);
    for _ in 0..times {
        wake(&on, store, db, coll);
    }
}

fn wake(on: &impl Fn(&str) -> bool, store: &str, db: &str, coll: &str) {
    #[allow(unused_mut)]
    let mut builder = secantus_mdb::Server::builder()
        .storage_path(store)
        .cache_size("64M")
        .preallocate_log(!on("--no-preallocate"));
    #[cfg(unix)]
    let socket = std::env::temp_dir().join(format!("wake-{}.sock", std::process::id()));
    #[cfg(unix)]
    if on("--unix") {
        builder =
            builder.unix_listener(std::os::unix::net::UnixListener::bind(&socket).expect("bind"));
    }
    let idle = pss_mb();

    let t0 = Instant::now();
    let server = builder.start().expect("open");
    let open = t0.elapsed();
    let tcp = || {
        let mut s = TcpStream::connect(server.address()).unwrap();
        s.set_nodelay(true).unwrap();
        converse(&mut s, t0, db, coll)
    };
    #[cfg(unix)]
    let [ready, first] = if on("--unix") {
        let mut s = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        std::fs::remove_file(&socket).unwrap();
        converse(&mut s, t0, db, coll)
    } else {
        tcp()
    };
    #[cfg(not(unix))]
    let [ready, first] = tcp();

    std::thread::sleep(Duration::from_millis(100));
    let awake = pss_mb();
    let t1 = Instant::now();
    server.close().expect("a clean close");
    let close = t1.elapsed();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    println!(
        "{{\"open\":{:.2},\"ready\":{:.2},\"first\":{:.2},\"close\":{:.2},\
         \"idle_mb\":{idle:.1},\"awake_mb\":{awake:.1}}}",
        ms(open),
        ms(ready),
        ms(first),
        ms(close),
    );
}
