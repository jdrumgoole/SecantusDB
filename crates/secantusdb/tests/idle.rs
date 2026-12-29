//! What a server nobody uses costs, and that its background jobs still hear
//! at once what they sleep through.

use std::time::{Duration, Instant};

use bson::{doc, Document};
use mongodb::sync::Client;
use secantus_mdb::Server;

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

/// Each thread of this process, with how often it has given up the processor.
#[cfg(target_os = "linux")]
fn waits() -> u64 {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| std::fs::read_to_string(t.unwrap().path().join("status")).ok())
        .filter_map(|status| {
            let line = status.lines().find(|l| l.starts_with("voluntary_ctxt"))?;
            line.split_whitespace().nth(1)?.parse::<u64>().ok()
        })
        .sum()
}

#[cfg(target_os = "linux")]
#[test]
fn a_server_nobody_uses_hardly_wakes() {
    let _server = Server::builder().diagnostic_data(false).start().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let before = waits();
    std::thread::sleep(Duration::from_secs(4));
    let each_second = (waits() - before) / 4;
    // Its journal's and its execution control's ten each, and WiredTiger's.
    assert!(each_second < 80, "it wakes {each_second} times a second");
}
