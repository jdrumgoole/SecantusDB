//! What a server nobody uses costs, and that its background jobs still hear
//! at once what they sleep through.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bson::{doc, Document};
use mongodb::sync::Client;
use secantus_mdb::Server;

/// One server at a time: the wakes counted are the whole process's.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

fn admin(client: &Client, command: Document) -> Document {
    client.database("admin").run_command(command).run().unwrap()
}

/// When the latest sample was taken.
fn sampled(client: &Client) -> Option<bson::DateTime> {
    let answer = admin(client, doc! {"getDiagnosticData": 1});
    answer
        .get_document("data")
        .unwrap()
        .get_datetime("start")
        .ok()
        .copied()
}

#[test]
fn sampling_is_switched_and_sped_up_at_once() {
    let _alone = alone();
    let server = Server::builder().diagnostic_data(false).start().unwrap();
    let client = Client::with_uri_str(server.uri()).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(sampled(&client), None);
    let period = |ms: i32| {
        admin(
            &client,
            doc! {"setParameter": 1, "diagnosticDataCollectionPeriodMillis": ms},
        );
    };
    // A minute's sleep is cut short by a new period and by the stop.
    period(60_000);
    admin(
        &client,
        doc! {"setParameter": 1, "diagnosticDataCollectionEnabled": true},
    );
    period(100);
    let asked = Instant::now();
    while sampled(&client).is_none() {
        assert!(asked.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    period(60_000);
    drop(client);
    let stopping = Instant::now();
    server.close().unwrap();
    assert!(
        stopping.elapsed() < Duration::from_secs(5),
        "{:?}",
        stopping.elapsed()
    );
}

/// How often each thread of this process has given up the processor.
#[cfg(target_os = "linux")]
fn waits() -> std::collections::HashMap<std::ffi::OsString, u64> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| {
            let t = t.unwrap();
            // A thread that ended since the directory was read has none.
            let status = std::fs::read_to_string(t.path().join("status")).ok()?;
            let line = status
                .lines()
                .find(|l| l.starts_with("voluntary_ctxt"))
                .expect("a thread's status counts its waits");
            let count = line.split_whitespace().nth(1).unwrap().parse().unwrap();
            Some((t.file_name(), count))
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn a_server_nobody_uses_hardly_wakes() {
    let _alone = alone();
    let _server = Server::builder().diagnostic_data(false).start().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let before = waits();
    std::thread::sleep(Duration::from_secs(4));
    // A thread that started since has all its waits counted.
    let woke: u64 = waits()
        .iter()
        .map(|(thread, now)| now.saturating_sub(before.get(thread).copied().unwrap_or(0)))
        .sum();
    let each_second = woke / 4;
    // Its journal's and its execution control's ten each, and WiredTiger's.
    assert!(each_second < 80, "it wakes {each_second} times a second");
    assert!(each_second > 0, "nothing was counted");
}
