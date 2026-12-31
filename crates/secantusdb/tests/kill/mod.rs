//! A server killed while clients write and read: what a `majority` read
//! showed is there after a restart. The server runs in this test program run
//! again as a child.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mongodb::bson::{doc, Document};
use mongodb::options::{ReadConcern, WriteConcern};
use mongodb::sync::{Client, Collection};
use secantus_mdb::Server;

const CHILD: &str = "SECANTUS_TEST_KILLED_SERVER_IN";
/// Each writer has the `_id`s from its number times this, in order.
const RANGE: i32 = 1_000_000;
const WRITERS: i32 = 3;
const LISTENS: &str = "listening on ";

/// Run `serve` as a child and return it with its port. It ends with this
/// process, whose end closes its standard input.
fn start(test: &str, dir: &Path) -> (Child, u16) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD, dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    match port_said(&mut out) {
        Ok(port) => {
            // The rest of its output is taken off its hands.
            std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));
            (child, port)
        }
        Err(said) => {
            let ended = child.wait().unwrap();
            panic!("the server did not start ({ended}): {said}");
        }
    }
}

/// The port the child says it listens on, or all it said if it ended first.
fn port_said(out: &mut impl BufRead) -> Result<u16, String> {
    let mut said = String::new();
    loop {
        let from = said.len();
        if out.read_line(&mut said).unwrap() == 0 {
            return Err(said);
        }
        if let Some((_, port)) = said[from..].split_once(LISTENS) {
            return Ok(port.trim().parse().unwrap());
        }
    }
}

fn collection(port: u16) -> Collection<Document> {
    let uri = format!(
        "mongodb://127.0.0.1:{port}/?directConnection=true&retryReads=false\
         &retryWrites=false&serverSelectionTimeoutMS=10000"
    );
    Client::with_uri_str(uri)
        .unwrap()
        .database("app")
        .collection("c")
}

/// `test` calls this and nothing else. `serve` starts a server on what is in
/// a directory: the first time nothing is, later what a killed one left.
pub fn majority_reads_outlive_a_kill(test: &str, rounds: u64, serve: impl Fn(&Path) -> Server) {
    if let Some(dir) = std::env::var_os(CHILD) {
        let server = serve(Path::new(&dir));
        println!("{LISTENS}{}", server.port());
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        return;
    }
    let mut gone = Vec::new();
    for round in 0..rounds {
        let dir = tempfile::tempdir().unwrap();
        let (mut server, port) = start(test, dir.path());
        collection(port)
            .insert_one(doc! {"_id": -1})
            .write_concern(WriteConcern::majority())
            .run()
            .unwrap();
        let clients: Vec<_> = (0..WRITERS)
            .map(|w| {
                std::thread::spawn(move || {
                    let coll = collection(port);
                    for id in w * RANGE.. {
                        // Until the server is gone.
                        if coll
                            .insert_one(doc! {"_id": id})
                            .write_concern(WriteConcern::builder().w(Some(1.into())).build())
                            .run()
                            .is_err()
                        {
                            return;
                        }
                    }
                });
                std::thread::spawn(move || {
                    let coll = collection(port);
                    let first = w * RANGE;
                    let mut seen = first - 1;
                    // The newest of this writer's documents, until the
                    // server is gone.
                    while let Ok(newest) = coll
                        .find_one(doc! {"_id": {"$gte": first, "$lt": first + RANGE}})
                        .sort(doc! {"_id": -1})
                        .read_concern(ReadConcern::majority())
                        .run()
                    {
                        let id = newest.map_or(first - 1, |d| d.get_i32("_id").unwrap());
                        assert!(id >= seen, "a later read showed less");
                        seen = id;
                    }
                    (first, seen)
                })
            })
            .collect();
        let until = Instant::now() + Duration::from_millis(500 + 61 * round);
        std::thread::sleep(until - Instant::now());
        server.kill().unwrap();
        server.wait().unwrap();
        let seen: Vec<(i32, i32)> = clients.into_iter().map(|c| c.join().unwrap()).collect();

        let (mut server, port) = start(test, dir.path());
        let coll = collection(port);
        let mut shown = 0;
        for (first, last) in seen {
            let left = coll
                .count_documents(doc! {"_id": {"$gte": first, "$lte": last}})
                .run()
                .unwrap();
            let read = (last + 1 - first) as u64;
            if left != read {
                gone.push(format!("round {round}: {} of {read}", read - left));
            }
            shown += read;
        }
        server.kill().unwrap();
        server.wait().unwrap();
        assert!(shown > 0, "round {round}: nothing was read before the kill");
    }
    assert!(
        gone.is_empty(),
        "documents a majority read showed and the kill took: {gone:?}"
    );
}
