//! Opening a store again: after a clean close and after a kill, over a Unix
//! socket the caller made, in a process [`secantus_mdb::prepare`]d ahead.

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};

use bson::{doc, Document};
use mongodb::sync::Client;
use secantus_mdb::Server;

fn client(uri: &str) -> Client {
    Client::with_uri_str(uri).expect("client")
}

/// A process killed with SIGKILL while it serves: every write it had
/// acknowledged as journaled is there when the store is opened again.
#[test]
fn journaled_writes_survive_a_kill() {
    const CHILD: &str = "SECANTUS_WAKE_KILL_CHILD";
    if let Ok(store) = std::env::var(CHILD) {
        let server = Server::builder()
            .storage_path(store)
            .preallocate_log(std::env::var("SECANTUS_WAKE_PREALLOCATE").is_ok())
            .start()
            .unwrap();
        println!("\nserving {}", server.uri());
        loop {
            std::thread::park();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    {
        let server = Server::builder().storage_path(&store).start().unwrap();
        let c = client(&server.uri());
        c.database("app")
            .collection::<Document>("c")
            .insert_one(doc! {"_id": 0})
            .run()
            .unwrap();
        server.close().unwrap();
    }
    for round in 1..=2 {
        // The first killed with its log preallocated, the second without.
        let mut command = Command::new(std::env::current_exe().unwrap());
        if round == 1 {
            command.env("SECANTUS_WAKE_PREALLOCATE", "1");
        }
        let mut child = command
            .args(["--exact", "journaled_writes_survive_a_kill", "--nocapture"])
            .env(CHILD, &store)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let uri = std::io::BufReader::new(child.stdout.take().unwrap())
            .lines()
            .find_map(|l| l.unwrap().strip_prefix("serving ").map(str::to_string))
            .expect("the child serves");
        let c = client(&uri);
        let docs: Vec<Document> = (0..200).map(|i| doc! {"_id": round * 1000 + i}).collect();
        c.database("app")
            .run_command(doc! {"insert": "c", "documents": docs,
            "writeConcern": {"w": 1, "j": true}})
            .run()
            .unwrap();
        // SIGKILL: no destructor, no close, no flush.
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let server = Server::builder().storage_path(&store).start().unwrap();
    let c = client(&server.uri());
    let coll = c.database("app").collection::<Document>("c");
    assert_eq!(coll.count_documents(doc! {}).run().unwrap(), 401);
    assert_eq!(coll.estimated_document_count().run().unwrap(), 401);
    coll.insert_one(doc! {"_id": "after"}).run().unwrap();
    server.close().unwrap();
    // And cleanly closed from there.
    let server = Server::builder().storage_path(&store).start().unwrap();
    let coll = client(&server.uri())
        .database("app")
        .collection::<Document>("c");
    assert_eq!(coll.count_documents(doc! {}).run().unwrap(), 402);
}

/// The spill engine is opened by the first group past its budget when it is
/// not by the start, which removes what a killed server left of one.
#[test]
fn the_spill_engine_is_opened_by_the_first_spill() {
    let dir = tempfile::tempdir().unwrap();
    let spilldb = dir.path().join("_tmp").join("spilldb");
    std::fs::create_dir_all(spilldb.join("left")).unwrap();
    let server = Server::builder()
        .storage_path(dir.path())
        .spill_at_start(false)
        .start()
        .unwrap();
    assert!(!spilldb.exists());
    let c = client(&server.uri());
    let coll = c.database("app").collection::<Document>("c");
    let docs: Vec<Document> = (0..2000)
        .map(|i| doc! {"_id": i, "n": (i * 7919) % 2000, "pad": "x".repeat(200)})
        .collect();
    coll.insert_many(docs).run().unwrap();
    assert!(!spilldb.exists());
    c.database("admin")
        .run_command(doc! {
            "setParameter": 1,
            "internalDocumentSourceGroupMaxMemoryBytes": 100_000,
            "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill": 100_000,
        })
        .run()
        .unwrap();
    let mut groups: Vec<i32> = coll
        .aggregate([doc! {"$group": {"_id": "$n", "pads": {"$push": "$pad"}}}])
        .run()
        .unwrap()
        .map(|d| d.unwrap().get_i32("_id").unwrap())
        .collect();
    groups.sort_unstable();
    assert_eq!(groups, (0..2000).collect::<Vec<_>>());
    assert!(spilldb.exists());
    let status = c
        .database("admin")
        .run_command(doc! {"serverStatus": 1})
        .run()
        .unwrap();
    assert!(status.contains_key("spillWiredTiger"));
    server.close().unwrap();
}

/// `prepare` serves a store of its own; the ones opened after it have
/// nothing of it, and it may be called again at any time.
#[test]
fn a_prepared_process_opens_stores_that_know_nothing_of_it() {
    let dir = tempfile::tempdir().unwrap();
    secantus_mdb::prepare().unwrap();
    let server = Server::builder()
        .storage_path(dir.path().join("store"))
        .start()
        .unwrap();
    secantus_mdb::prepare().unwrap();
    let c = client(&server.uri());
    assert_eq!(
        c.list_database_names().run().unwrap(),
        ["admin", "config", "local"]
    );
    let test = c.database("test");
    assert!(test.list_collection_names().run().unwrap().is_empty());
    server.close().unwrap();
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;

    fn uri(path: &std::path::Path) -> String {
        let path = path.to_str().unwrap().replace('/', "%2F");
        format!("mongodb://{path}/?directConnection=true")
    }

    /// The caller's socket is served, with no TCP port bound beside it; a
    /// client that connected before the server started is answered; and the
    /// socket outlives the server, for the next one to serve.
    #[test]
    fn a_callers_unix_socket_is_served_by_one_server_after_another() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sock");
        let listener = Arc::new(UnixListener::bind(&path).unwrap());
        for round in 0..2 {
            // Queued in the backlog: nothing serves the socket yet.
            let early = UnixStream::connect(&path).unwrap();
            let server = Server::builder()
                .storage_path(dir.path().join("store"))
                .unix_listener(listener.clone())
                .start()
                .unwrap();
            assert_eq!(server.port(), 27017);
            super::ping(early);
            let c = client(&uri(&path));
            let coll = c.database("app").collection::<Document>("c");
            assert_eq!(coll.count_documents(doc! {}).run().unwrap(), round);
            coll.insert_one(doc! {}).run().unwrap();
            server.close().unwrap();
            assert!(path.exists(), "the server removed a socket it did not make");
        }
    }
}

/// Stopping wakes what waits on a client instead of waiting for it: an idle
/// connection is closed, and a monitor's streamed `hello` is ended with a
/// reply that says nothing follows, not with a dropped connection.
#[test]
fn stopping_ends_idle_connections_and_a_streamed_hello() {
    const MORE_TO_COME: u32 = 1 << 1;
    const EXHAUST_ALLOWED: u32 = 1 << 16;
    let server = Server::start().unwrap();
    let mut idle = TcpStream::connect(server.address()).unwrap();
    ping(&mut idle);
    let mut monitor = TcpStream::connect(server.address()).unwrap();
    let (_, hello) = call(&mut monitor, 0, &doc! {"hello": 1, "$db": "admin"});
    send(
        &mut monitor,
        EXHAUST_ALLOWED,
        &doc! {"hello": 1, "$db": "admin", "maxAwaitTimeMS": 60_000,
        "topologyVersion": hello.get_document("topologyVersion").unwrap().clone()},
    );
    // Let the server take it up.
    std::thread::sleep(std::time::Duration::from_millis(300));
    let stopping = std::time::Instant::now();
    server.close().unwrap();
    assert!(
        stopping.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        stopping.elapsed()
    );
    loop {
        let (flags, reply) = receive(&mut monitor);
        assert_eq!(reply.get_f64("ok"), Ok(1.0), "{reply}");
        if flags & MORE_TO_COME == 0 {
            break;
        }
    }
    assert_eq!(idle.read(&mut [0u8; 1]).unwrap(), 0);
}

/// One `ping` over a raw connection.
fn ping(mut s: impl Read + Write) {
    let (_, reply) = call(&mut s, 0, &doc! {"ping": 1, "$db": "admin"});
    assert_eq!(reply.get_f64("ok"), Ok(1.0), "{reply}");
}

fn call(s: &mut (impl Read + Write), flags: u32, command: &Document) -> (u32, Document) {
    send(s, flags, command);
    receive(s)
}

/// One OP_MSG.
fn send(s: &mut impl Write, flags: u32, command: &Document) {
    let body = bson::to_vec(command).unwrap();
    let mut m = Vec::new();
    for n in [(21 + body.len()) as u32, 1, 0, 2013, flags] {
        m.extend(n.to_le_bytes());
    }
    m.push(0);
    m.extend(body);
    s.write_all(&m).unwrap();
}

/// One OP_MSG's flags and document.
fn receive(s: &mut impl Read) -> (u32, Document) {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).unwrap();
    let mut reply = vec![0u8; u32::from_le_bytes(len) as usize - 4];
    s.read_exact(&mut reply).unwrap();
    let flags = u32::from_le_bytes(reply[12..16].try_into().unwrap());
    (flags, bson::from_slice(&reply[17..]).unwrap())
}
