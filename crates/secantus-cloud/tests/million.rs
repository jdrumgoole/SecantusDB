//! What a million sleeping databases cost the host: run by hand with
//! `cargo test --release -p secantus-cloud --test million -- --ignored --nocapture`.

use std::time::Instant;

use secantus_cloud::auth::Verifier;
use secantus_cloud::catalogue::{Catalogue, DbId, Engine, Record};

fn resident_mb() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("procfs");
    let line = status.lines().find(|l| l.starts_with("VmRSS:"));
    let kb = line.and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok());
    kb.expect("a VmRSS line") / 1024.0
}

#[tokio::test]
#[ignore = "writes a million records; a measurement"]
async fn a_million_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.redb");
    let verifier = Verifier::derive("pw").unwrap();
    let mut some = Vec::new();
    {
        let catalogue = Catalogue::open(&path).unwrap();
        for batch in 0..100 {
            let records: Vec<Record> = (0..10_000)
                .map(|_| {
                    let id = DbId::random();
                    Record {
                        volume: id.to_string(),
                        id,
                        name: None,
                        engine: Engine::Mongodb,
                        parent: None,
                        created_ms: batch,
                        user: "app".into(),
                        verifier: verifier.clone(),
                        deleting: false,
                    }
                })
                .collect();
            some.extend(records.iter().take(100).map(|r| r.id.clone()));
            catalogue.learn(records, u64::MAX / 2).await.unwrap();
        }
    }
    let empty = resident_mb();
    let started = Instant::now();
    let catalogue = Catalogue::open(&path).unwrap();
    let opened = started.elapsed();
    let mut times: Vec<_> = some
        .iter()
        .map(|id| {
            let started = Instant::now();
            assert!(catalogue.get(id).unwrap().is_some());
            started.elapsed()
        })
        .collect();
    times.sort();
    assert_eq!(catalogue.len().unwrap(), 1_000_000);
    println!(
        "a million: file {} MB, opened in {opened:?}, {} lookups p50 {:?} p99 {:?}, resident {empty:.0} -> {:.0} MB",
        std::fs::metadata(&path).unwrap().len() >> 20,
        times.len(),
        times[times.len() / 2],
        times[times.len() * 99 / 100],
        resident_mb(),
    );
}
