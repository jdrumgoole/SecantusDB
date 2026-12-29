//! What a statement over a table larger than the store's cache holds in
//! memory. One test: it measures its whole process.
#![cfg(target_os = "linux")]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use secantus_core::process_memory;
use secantus_pg::PgServer;
use tokio::runtime::Runtime;
use tokio_postgres::NoTls;

/// This process's own memory, in MB.
fn own() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("RssAnon")).unwrap();
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        >> 10
}

/// What `f` answers, and the most the process held meanwhile.
fn peak<T>(f: impl FnOnce() -> T) -> (T, u64) {
    let (most, done) = (AtomicU64::new(own()), AtomicBool::new(false));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                most.fetch_max(own(), Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let out = f();
        done.store(true, Ordering::Relaxed);
        (out, most.load(Ordering::Relaxed))
    })
}

/// The rows take 250 MB, the cache 64.
#[test]
fn maintenance_does_not_hold_a_table_in_memory() {
    let store = tempfile::tempdir().unwrap();
    let server = PgServer::builder()
        .storage_path(store.path())
        .preallocate_log(false)
        .cache_size("64M")
        .start()
        .unwrap();
    let rt = Runtime::new().unwrap();
    let client = rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.dsn(), NoTls).await.unwrap();
        tokio::spawn(connection);
        client
    });
    let run = |sql: &str| rt.block_on(client.batch_execute(sql));
    // Its own workers would read the table at any moment.
    run("alter system set autovacuum = off").unwrap();
    run("select pg_reload_conf()").unwrap();
    run("create extension vector").unwrap();
    run("create table t (id int primary key, v text, near vector(8))").unwrap();
    for from in (0..20_000).step_by(1000) {
        run(&format!(
            "insert into t select g, repeat(md5(g::text), 400), \
             (select array_agg(random()) from generate_series(1, 8) where g = g)::vector \
             from generate_series({from}, {from} + 999) g"
        ))
        .unwrap();
    }
    run("delete from t where id % 10 = 0").unwrap();
    for sql in [
        "vacuum t",
        "analyze t",
        "create index on t using hnsw (near vector_l2_ops)",
        "vacuum analyze t",
    ] {
        let before = own();
        let (answer, most) = peak(|| run(sql));
        answer.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert!(most < before + 110, "{sql}: {before} MB, then {most}");
    }
    // One that does hold it is refused, with the server still there, once
    // the process has a limit.
    fn give_back() {
        // SAFETY: takes no pointer, and may be called at any time.
        unsafe { libc::malloc_trim(0) };
    }
    give_back();
    process_memory::watch(120 << 20, give_back).unwrap();
    let limit = own() + 120;
    for sql in [
        "drop index t_near_idx",
        "select count(*) from t where v is not null",
        "select id from t where near is null",
        "select id from t order by id desc",
        "select id, near <-> (select near from t where id = 1) d from t order by d limit 3",
        "select id from t where lower(v) <> 'a' order by near <#> (select near from t where id = 1) limit 3",
    ] {
        run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let (answer, most) = peak(|| run("alter table t alter v type varchar using v || 'x'"));
    let refused = answer.expect_err("it fits");
    assert_eq!(
        refused.code().map(|c| c.code()),
        Some("53200"),
        "{refused:?}"
    );
    assert!(most < limit + 60, "{most} MB, with {limit} allowed");
    let rows = rt.block_on(client.query_one("select count(*) from t", &[]));
    assert_eq!(rows.unwrap().get::<_, i64>(0), 18_000);
}
