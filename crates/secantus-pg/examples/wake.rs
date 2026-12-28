//! Times a wake as a service that starts processes ahead of need sees it:
//! from "open this store" to the first correct reply, then the clean close.
//!
//! `wake [--prepare] [--unix] [--no-preallocate] [--repeat=<n>] <store> <sql> <expected>`
//! prints one JSON line: milliseconds from the open to the server being up
//! (`open`), to a client logged in (`ready`) and to the reply to `<sql>`,
//! which must contain `<expected>` (`first`); then the clean close; then the
//! process's proportional memory before and after the wake.
//!
//! `--prepare` calls [`secantus_pg::prepare`] first, untimed. `--unix`
//! serves a Unix socket made before the open instead of a TCP port.
//! `--repeat` wakes the store that many times, a line each, for a profiler.
//! `--no-preallocate` turns off the log's preallocation.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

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

fn until_ready(s: &mut impl Read) -> Vec<u8> {
    let mut got = Vec::new();
    let mut buf = [0u8; 65536];
    while !got.ends_with(b"Z\0\0\0\x05I") {
        let n = s.read(&mut buf).expect("read");
        assert!(n > 0, "closed: {}", String::from_utf8_lossy(&got));
        got.extend_from_slice(&buf[..n]);
    }
    got
}

/// Log in, run `sql`, and time both from `t0`.
fn converse(s: &mut (impl Read + Write), t0: Instant, sql: &str, want: &str) -> [Duration; 2] {
    let body = b"user\0postgres\0database\0postgres\0\0";
    let mut m = Vec::new();
    m.extend(((body.len() + 8) as u32).to_be_bytes());
    m.extend(196_608u32.to_be_bytes());
    m.extend(body);
    s.write_all(&m).unwrap();
    until_ready(s);
    let ready = t0.elapsed();
    let mut m = vec![b'Q'];
    m.extend(((sql.len() + 5) as u32).to_be_bytes());
    m.extend(sql.as_bytes());
    m.push(0);
    s.write_all(&m).unwrap();
    let reply = until_ready(s);
    let first = t0.elapsed();
    let reply = String::from_utf8_lossy(&reply);
    assert!(reply.contains(want), "{reply}");
    [ready, first]
}

fn main() {
    let (flags, rest): (Vec<String>, Vec<String>) =
        std::env::args().skip(1).partition(|a| a.starts_with("--"));
    let on = |flag: &str| flags.iter().any(|f| f == flag);
    let [store, sql, want] = rest.as_slice() else {
        panic!("usage: wake [--prepare] [--unix] [--no-preallocate] [--repeat=<n>] <store> <sql> <expected>");
    };
    if on("--prepare") {
        secantus_pg::prepare().expect("prepare");
    }
    let times = flags
        .iter()
        .find_map(|f| f.strip_prefix("--repeat=")?.parse().ok())
        .unwrap_or(1);
    for _ in 0..times {
        wake(&on, store, sql, want);
    }
}

fn wake(on: &impl Fn(&str) -> bool, store: &str, sql: &str, want: &str) {
    #[allow(unused_mut)]
    let mut builder = secantus_pg::PgServer::builder()
        .storage_path(store)
        .cache_size("64M")
        .preallocate_log(!on("--no-preallocate"))
        .trust_unknown_users(true);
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
        converse(&mut s, t0, sql, want)
    };
    #[cfg(unix)]
    let [ready, first] = if on("--unix") {
        let mut s = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        std::fs::remove_file(&socket).unwrap();
        converse(&mut s, t0, sql, want)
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
