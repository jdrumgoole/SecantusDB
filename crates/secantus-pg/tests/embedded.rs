//! The embedded serve path: `bind` → `address()` → a client → `stop()`.
//!
//! The durability test here is the reason this file exists. `stop()` is what
//! runs WiredTiger's close-checkpoint, and if the handle did not OWN the store
//! the checkpoint would silently not happen -- the failure mode measured on
//! 2026-08-31, where a `CREATE TABLE` + `INSERT` the client had been told
//! succeeded was gone after the process died. So the test acknowledges writes
//! over the real wire, stops, reopens the same home in a fresh server, and
//! reads them back.
//!
//! The reopen has two teeth, both of which were checked by making `stop()` leak
//! the store: WiredTiger refuses a second `wiredtiger_open` on a home this
//! process still holds (`Resource busy`), and the rows have to come back.

use std::sync::Arc;

use secantus_pg::{bind, DatabaseRegistry, RunningPgServer};
use secantus_storage::Storage;
use tempfile::TempDir;
use tokio::runtime::Runtime;

fn start(home: &std::path::Path) -> RunningPgServer {
    let storage = Storage::open(home.to_str().expect("utf-8 home")).expect("open storage");
    let databases = Arc::new(DatabaseRegistry::new("postgres", Vec::new()));
    bind("127.0.0.1:0", storage, databases).expect("bind")
}

/// Run `sql` statements against the server and return the rows of the last
/// `query`, if any. The client runtime is the TEST's, never the server's.
/// (These tests call `stop()` outside `block_on`; the async tests at the end
/// of the file cover stopping and dropping INSIDE a runtime.)
fn run(rt: &Runtime, server: &RunningPgServer, statements: &[&str]) {
    rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
            .await
            .expect("connect");
        let handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        for sql in statements {
            client.simple_query(sql).await.expect(sql);
        }
        drop(client);
        let _ = handle.await;
    });
}

fn query_i32_column(rt: &Runtime, server: &RunningPgServer, sql: &str) -> Vec<i32> {
    rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
            .await
            .expect("connect");
        let handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        let rows = client.query(sql, &[]).await.expect(sql);
        let values: Vec<i32> = rows.iter().map(|r| r.get(0)).collect();
        drop(client);
        let _ = handle.await;
        values
    })
}

#[test]
fn binds_an_ephemeral_port_and_serves_it() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());

    // `127.0.0.1:0` resolved to a real port BEFORE `bind` returned -- that is
    // what makes the ephemeral-port form usable, with no window in which the
    // port is chosen but not yet listened on.
    let address = server.address();
    assert_ne!(address.port(), 0, "kernel-assigned port not reported back");

    let rt = Runtime::new().expect("runtime");
    run(&rt, &server, &["SELECT 1"]);

    server.stop();

    // The listener is gone once stopped.
    assert!(
        std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(500))
            .and_then(|s| {
                // A connect can still be accepted by a lingering backlog entry
                // on some platforms; a read then returns EOF immediately.
                use std::io::Read;
                s.set_read_timeout(Some(std::time::Duration::from_millis(500)))?;
                let mut buf = [0u8; 1];
                let n = (&s).read(&mut buf)?;
                if n == 0 {
                    Err(std::io::Error::other("eof"))
                } else {
                    Ok(())
                }
            })
            .is_err(),
        "server still serving after stop()"
    );
}

#[test]
fn acknowledged_writes_survive_stop_and_reopen() {
    let dir = TempDir::new().expect("tempdir");
    let rt = Runtime::new().expect("runtime");

    let mut server = start(dir.path());
    run(
        &rt,
        &server,
        &[
            "CREATE TABLE survivors (n int)",
            "INSERT INTO survivors VALUES (1), (2), (3)",
        ],
    );
    // The close-checkpoint runs here, because the handle owns the store.
    server.stop();

    // A NEW server over the same home: both the catalog entry for the table and
    // its rows have to be there. Losing either is silent data loss -- the
    // client was told both writes succeeded.
    let reopened = start(dir.path());
    let rows = query_i32_column(&rt, &reopened, "SELECT n FROM survivors ORDER BY n");
    assert_eq!(
        rows,
        vec![1, 2, 3],
        "rows acknowledged before stop() did not survive"
    );
    drop(reopened);
}

/// A pooled PostgreSQL connection never hangs up on its own, so `stop()` has to
/// TELL it to finish rather than wait for it. Before the shutdown watch, an
/// open connection made every `stop()` block for the full drain timeout --
/// measured at 10.8s from Python, which is not a one-or-two-line ergonomic.
///
/// What is timed is how soon the server hangs up on the connection. The rest
/// of `stop()` is nearly all the store's close-checkpoint, 0.3 to 2.3 s on a
/// debug build on the M1 where the drain took 15 ms or less; one 3 s bound
/// over both kept failing with the drain working (RP-1132). The whole of `stop()` has only to
/// be shorter than the drain's timeout, which a drain that waits it out
/// cannot be, even if the socket closed early.
#[test]
fn stop_does_not_wait_on_an_idle_connection() {
    const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    let dir = TempDir::new().expect("tempdir");
    let rt = Runtime::new().expect("runtime");
    let mut server = start(dir.path());

    // A connection deliberately left OPEN across the stop, and when it ended.
    let (ended, hung_up) = std::sync::mpsc::channel();
    let client = rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
            .await
            .expect("connect");
        tokio::spawn(async move {
            let _ = connection.await;
            let _ = ended.send(std::time::Instant::now());
        });
        client
            .simple_query("CREATE TABLE held (n int)")
            .await
            .expect("create");
        client
            .simple_query("INSERT INTO held VALUES (1)")
            .await
            .expect("insert");
        client
    });

    let started = std::time::Instant::now();
    server.stop();
    let elapsed = started.elapsed();
    // Before the client is dropped, which would end the connection itself.
    let drained = hung_up
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("stop() left the connection open")
        .duration_since(started);
    drop(client);
    assert!(
        drained < std::time::Duration::from_secs(3),
        "stop() took {drained:?} to end an idle connection"
    );
    assert!(
        elapsed < DRAIN_TIMEOUT,
        "stop() took {elapsed:?}, as long as the drain's timeout"
    );

    // And it still checkpointed on the way out.
    let reopened = start(dir.path());
    let rows = query_i32_column(&rt, &reopened, "SELECT n FROM held");
    assert_eq!(rows, vec![1]);
    drop(reopened);
}

#[test]
fn stop_is_idempotent_and_drop_is_safe() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    server.stop();
    server.stop();
    server.stop();
    // Drop after an explicit stop must not double-close the store.
    drop(server);

    // And the store is still openable afterwards, which it would not be if the
    // teardown had left WiredTiger's lock or its files in a bad state.
    let again = start(dir.path());
    drop(again);
}

/// Serve, write, and let the handle go out of scope -- all INSIDE an async
/// test, which is how a Rust caller writes one. Then reopen the same home
/// (still inside the runtime) and read the rows back, so a drop that returned
/// without checkpointing fails here rather than passing quietly.
///
/// `stop()` shuts down the server's OWN tokio runtime, and tokio refuses that
/// from an async context ("Cannot drop a runtime in a context where blocking is
/// not allowed"), so this panicked in `Drop`. The helpers above keep every
/// `stop()` outside `block_on` for exactly that reason; a user would not know to.
async fn serve_write_and_drop_inside_a_runtime() {
    let dir = TempDir::new().expect("tempdir");
    {
        let server = start(dir.path());
        let (client, connection) = tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
            .await
            .expect("connect");
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        client
            .batch_execute("CREATE TABLE kept (n int); INSERT INTO kept VALUES (7)")
            .await
            .expect("write");
        drop(client);
        let _ = driver.await;
        drop(server);
    }
    let mut reopened = start(dir.path());
    let (client, connection) = tokio_postgres::connect(&reopened.dsn(), tokio_postgres::NoTls)
        .await
        .expect("reconnect");
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let rows = client.query("SELECT n FROM kept", &[]).await.expect("read");
    let values: Vec<i32> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(
        values,
        vec![7],
        "a write acknowledged before the drop was lost"
    );
    drop(client);
    let _ = driver.await;
    // An explicit stop() inside the runtime, then the drop that follows it.
    reopened.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_inside_a_current_thread_runtime_is_safe() {
    serve_write_and_drop_inside_a_runtime().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_inside_a_multi_thread_runtime_is_safe() {
    serve_write_and_drop_inside_a_runtime().await;
}

/// READ COMMITTED blocks that have written are moved onto a fresh snapshot
/// at a statement's start whenever anything committed since -- here,
/// constantly, from autocommit writers on other connections. Every move
/// replays the block's writes; none of it may fail a statement PostgreSQL
/// would run (a 40001 here was the regression), lose a write, or apply one
/// twice. The counter row is updated by both sides, so a lost or doubled
/// update shows in its final value.
#[test]
fn concurrent_writers_under_the_read_committed_move() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    run(
        &rt,
        &server,
        &[
            "CREATE TABLE noise (k int)",
            "CREATE TABLE hot (id int PRIMARY KEY, n int)",
            "INSERT INTO hot SELECT g, 0 FROM generate_series(1, 8) g",
        ],
    );
    let dsn = server.dsn();
    let (noise_n, mover_n) = rt.block_on(async move {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let mut tasks = Vec::new();
        for w in 0..3i32 {
            let dsn = dsn.clone();
            tasks.push(tokio::spawn(async move {
                let (c, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
                    .await
                    .expect("connect");
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                let mut n = 0i64;
                while std::time::Instant::now() < deadline {
                    c.batch_execute(&format!(
                        "INSERT INTO noise VALUES ({w}); UPDATE hot SET n = n + 1 WHERE id = {}",
                        n % 8 + 1
                    ))
                    .await
                    .expect("autocommit writer");
                    n += 1;
                }
                (n, 0i64)
            }));
        }
        for m in 0..3i32 {
            let dsn = dsn.clone();
            tasks.push(tokio::spawn(async move {
                let (c, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
                    .await
                    .expect("connect");
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                let mut j = 0i64;
                while std::time::Instant::now() < deadline {
                    let t = format!("m{m}_{j}");
                    c.batch_execute(&format!(
                        "CREATE TABLE {t} (n int); INSERT INTO {t} VALUES (7)"
                    ))
                    .await
                    .expect("create in an implicit block");
                    c.batch_execute("BEGIN").await.expect("begin");
                    for step in [
                        format!("INSERT INTO {t} VALUES (8)"),
                        format!("UPDATE hot SET n = n + 1 WHERE id = {}", j % 8 + 1),
                        format!("INSERT INTO {t} VALUES (9)"),
                    ] {
                        c.batch_execute(&step).await.expect("statement in a block");
                    }
                    c.batch_execute("COMMIT").await.expect("commit");
                    let rows = c
                        .query(&format!("SELECT count(*) FROM {t}"), &[])
                        .await
                        .expect("count");
                    assert_eq!(rows[0].get::<_, i64>(0), 3, "{t}");
                    j += 1;
                }
                (0i64, j)
            }));
        }
        let mut totals = (0i64, 0i64);
        for t in tasks {
            let (a, b) = t.await.expect("task");
            totals.0 += a;
            totals.1 += b;
        }
        totals
    });
    let hot = query_i32_column(&rt, &server, "SELECT n FROM hot");
    let sum: i64 = hot.iter().map(|v| i64::from(*v)).sum();
    assert_eq!(
        sum,
        noise_n + mover_n,
        "an update was lost or applied twice"
    );
    let noise = query_i32_column(&rt, &server, "SELECT k FROM noise");
    assert_eq!(noise.len() as i64, noise_n);
    drop(rt);
    server.stop();
}

/// The shared-row-lock table is process-wide, and two stores open in one
/// process name their rows alike (`postgres`, the collection, the RecordId).
/// A FOR SHARE lock -- or the guard a moving transaction puts on its rows --
/// in one store blocked a write of the same-named row in the OTHER: under the
/// READ COMMITTED move that surfaced as a 40001 on a lone client
/// (`dropping_inside_a_multi_thread_runtime_is_safe`, beside the stress test
/// above). Rows are keyed by store now.
#[test]
fn a_row_lock_in_one_store_does_not_block_another_store() {
    let (da, db) = (
        TempDir::new().expect("tempdir"),
        TempDir::new().expect("tempdir"),
    );
    let mut a = start(da.path());
    let mut b = start(db.path());
    let rt = Runtime::new().expect("runtime");
    for s in [&a, &b] {
        run(
            &rt,
            s,
            &[
                "CREATE TABLE t (id int PRIMARY KEY, n int)",
                "INSERT INTO t VALUES (1, 0)",
            ],
        );
    }
    let (adsn, bdsn) = (a.dsn(), b.dsn());
    rt.block_on(async move {
        let connect = |dsn: String| async move {
            let (c, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
                .await
                .expect("connect");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            c
        };
        let ca = connect(adsn).await;
        let cb = connect(bdsn).await;
        ca.batch_execute("BEGIN; SELECT n FROM t WHERE id = 1 FOR SHARE")
            .await
            .expect("share lock in store A");
        cb.batch_execute("SET lock_timeout = '1s'; UPDATE t SET n = 1 WHERE id = 1")
            .await
            .expect("a write in store B is not blocked by store A's lock");
        ca.batch_execute("COMMIT").await.expect("commit");
    });
    drop(rt);
    a.stop();
    b.stop();
}

/// A READ COMMITTED block sees every commit made before its statement,
/// however much it has written: batch 54 left a block past 256 written
/// entries on its first write's snapshot. And a commit to a table the
/// statement does not read (or a sequence advance) does not make it replay
/// its writes -- the moves that remain are the ones a statement needs.
#[test]
fn a_long_read_committed_block_sees_later_commits() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    run(
        &rt,
        &server,
        &[
            "CREATE TABLE t (id serial PRIMARY KEY, data text)",
            "CREATE TABLE other (id serial PRIMARY KEY, v int)",
        ],
    );
    let dsn = server.dsn();
    rt.block_on(async move {
        let connect = || async {
            let (c, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
                .await
                .expect("connect");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            c
        };
        let a = connect().await;
        let b = connect().await;
        a.batch_execute("BEGIN").await.unwrap();
        for _ in 0..300 {
            // Each draws from the serial's sequence, advanced (and committed)
            // outside the block.
            a.execute("INSERT INTO t (data) VALUES ('a')", &[])
                .await
                .unwrap();
        }
        b.batch_execute("INSERT INTO t (data) VALUES ('b'); INSERT INTO other (v) VALUES (1)")
            .await
            .unwrap();
        // This INSERT reads `t` (its key), which b wrote: the block moves
        // onto a fresh snapshot, its 300 writes replayed, and carries on.
        a.execute("INSERT INTO t (data) VALUES ('a')", &[])
            .await
            .unwrap();
        let seen_t: i64 = a
            .query_one("SELECT count(*) FROM t WHERE data = 'b'", &[])
            .await
            .unwrap()
            .get(0);
        let seen_other: i64 = a
            .query_one("SELECT count(*) FROM other", &[])
            .await
            .unwrap()
            .get(0);
        let own: i64 = a
            .query_one("SELECT count(*) FROM t WHERE data = 'a'", &[])
            .await
            .unwrap()
            .get(0);
        a.batch_execute("COMMIT").await.unwrap();
        assert_eq!((seen_t, seen_other, own), (1, 1, 301));
    });
    server.stop();
}

/// An INSERT into a table whose only unique key is its primary key keeps its
/// block's snapshot across another session's INSERTs there (a clash on the
/// key is a write conflict, re-run to PostgreSQL's 23505) but not across an
/// UPDATE or DELETE: re-inserting a key another session deleted succeeds, as
/// on PostgreSQL 15.
#[test]
fn a_block_insert_sees_concurrent_deletes_and_duplicate_keys() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    run(
        &rt,
        &server,
        &[
            "CREATE TABLE d (id int PRIMARY KEY, v text)",
            "INSERT INTO d VALUES (1, 'old'), (2, 'x')",
        ],
    );
    let dsn = server.dsn();
    rt.block_on(async move {
        let connect = || async {
            let (c, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
                .await
                .expect("connect");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            c
        };
        let a = connect().await;
        let b = connect().await;
        a.batch_execute("BEGIN; INSERT INTO d VALUES (10, 'a')")
            .await
            .unwrap();
        b.batch_execute("DELETE FROM d WHERE id = 1").await.unwrap();
        a.batch_execute("INSERT INTO d VALUES (1, 'new')")
            .await
            .expect("the deleted key is free again");
        a.batch_execute("COMMIT").await.unwrap();

        a.batch_execute("BEGIN; INSERT INTO d VALUES (11, 'a')")
            .await
            .unwrap();
        b.batch_execute("INSERT INTO d VALUES (3, 'b')")
            .await
            .unwrap();
        let err = a
            .batch_execute("INSERT INTO d VALUES (3, 'a')")
            .await
            .expect_err("a committed duplicate key");
        assert_eq!(
            err.code(),
            Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION)
        );
        a.batch_execute("ROLLBACK").await.unwrap();
        let rows: Vec<(i32, String)> = b
            .query("SELECT id, v FROM d ORDER BY id", &[])
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(
            rows,
            vec![
                (1, "new".to_string()),
                (2, "x".to_string()),
                (3, "b".to_string()),
                (10, "a".to_string())
            ]
        );
    });
    server.stop();
}

/// A sequence is not transactional: inside a READ COMMITTED block that has
/// written, another session's `nextval` is seen at once (PostgreSQL 15:
/// `last_value` 2 here), and its own serial INSERTs' advances -- committed
/// outside the block -- do not make each later statement replay the block.
#[test]
fn a_block_reads_sequences_as_they_stand() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    run(
        &rt,
        &server,
        &[
            "CREATE SEQUENCE q",
            "CREATE TABLE s (id serial PRIMARY KEY, v int)",
        ],
    );
    let dsn = server.dsn();
    rt.block_on(async move {
        let connect = || async {
            let (c, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
                .await
                .expect("connect");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            c
        };
        let a = connect().await;
        let b = connect().await;
        a.batch_execute("BEGIN; INSERT INTO s (v) VALUES (1)")
            .await
            .unwrap();
        b.batch_execute("SELECT nextval('q'); SELECT nextval('q')")
            .await
            .unwrap();
        let last: i64 = a
            .query_one("SELECT last_value FROM q", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(last, 2);
        b.batch_execute("INSERT INTO s (v) VALUES (2)")
            .await
            .unwrap();
        let n: i64 = a
            .query_one("SELECT count(*) FROM s", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(n, 2);
        let next: i64 = a
            .query_one("SELECT nextval('q')", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(next, 3);
        a.batch_execute("COMMIT").await.unwrap();
    });
    server.stop();
}

/// A transaction moving onto a new snapshot guards its rows across the moment
/// its old transaction lets them go (`MoveGuard`). A writer that had already
/// been through the guard's check could write one of them right then: its
/// write stood in WiredTiger, uncommitted, while the guard turned the writer
/// away at its next check, so the writer waited for the mover and the mover's
/// replay collided with the writer's write for as long as it waited -- a cycle
/// PostgreSQL has no counterpart of, ended only by the replay giving up with a
/// 40001 (`concurrent_writers_under_the_read_committed_move`, once in CI).
/// The move now installs the guard and rolls back holding the write lock of
/// every collection it has written, which a writer holds from its check to
/// its write, so no writer is ever between the two.
///
/// The interleaving is forced: the writer is held between its check and its
/// write while the mover's block is moved. It is released when the move has
/// either begun to wait for the collection's lock (the move now) or already
/// rolled back (a move that does not take it): the writer then writes, into
/// the gap only if there is one.
///
/// A writer in a REPEATABLE READ block is turned away at the check itself,
/// which looks for the row's holder and takes the row in one step: it never
/// reaches the gap, and the mover's block moves while it waits. (A lone
/// statement has no snapshot to keep, and is held as at READ COMMITTED.)
#[test]
fn a_write_cannot_slip_in_under_a_moving_transactions_guard() {
    let _serial = HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    // One test, the cases in turn: the hook is process-wide. The writer's
    // statement is a lone autocommit one, the first write of a block, or a
    // write after others in its block: the server waits for the holder in a
    // different place for each.
    for isolation in ["read committed", "repeatable read"] {
        for writer in [
            "UPDATE rc_gap_hot SET n = n + 10 WHERE id = 1",
            "BEGIN; UPDATE rc_gap_hot SET n = n + 10 WHERE id = 1; COMMIT",
            "BEGIN; INSERT INTO rc_gap_noise VALUES (1); \
             UPDATE rc_gap_hot SET n = n + 10 WHERE id = 1; COMMIT",
        ] {
            a_write_slips_under_a_guard(isolation, writer);
        }
    }
}

fn a_write_slips_under_a_guard(writer_isolation: &str, writer_sql: &str) {
    use secantus_storage::{set_test_hook, TestPoint};
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    const T: &str = "rc_gap_hot";
    #[derive(Default)]
    struct Stage {
        armed: bool,
        parked: bool,
        go: bool,
        refused: bool,
        /// The writer was refused the row when it first asked for it.
        refused_at_once: bool,
    }
    let stage = Arc::new((Mutex::new(Stage::default()), Condvar::new()));
    let wait_until = {
        // Wait up to 20 s for `ready` (a stuck test fails, it does not hang).
        |stage: &Arc<(Mutex<Stage>, Condvar)>, ready: &dyn Fn(&Stage) -> bool| -> bool {
            let (lock, cv) = &**stage;
            let mut g = lock.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !ready(&g) {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return false;
                }
                g = cv.wait_timeout(g, left).unwrap().0;
            }
            true
        }
    };
    let hook_stage = Arc::clone(&stage);
    let hook = Arc::new(move |point: TestPoint, row: &(String, String, i64)| {
        if row.1 != T {
            return;
        }
        match point {
            TestPoint::AfterRowCheck => {
                let park = {
                    let (lock, cv) = &*hook_stage;
                    let mut g = lock.lock().unwrap();
                    let park = g.armed;
                    if park {
                        g.armed = false;
                        g.parked = true;
                        cv.notify_all();
                    }
                    park
                };
                if park {
                    wait_until(&hook_stage, &|g| g.go);
                }
            }
            TestPoint::AfterRollback => {
                let release = {
                    let (lock, cv) = &*hook_stage;
                    let mut g = lock.lock().unwrap();
                    let release = g.parked && !g.go;
                    if release {
                        g.go = true;
                        cv.notify_all();
                    }
                    release
                };
                if release {
                    // The writer writes its row now, into the gap, and is
                    // turned away by the guard at its next check.
                    wait_until(&hook_stage, &|g| g.refused);
                }
            }
            TestPoint::MoveLockWait => {
                let (lock, cv) = &*hook_stage;
                let mut g = lock.lock().unwrap();
                if g.parked {
                    g.go = true;
                    cv.notify_all();
                }
            }
            TestPoint::GuardedConflict => {
                let (lock, cv) = &*hook_stage;
                let mut g = lock.lock().unwrap();
                if g.armed {
                    g.armed = false;
                    g.parked = true;
                    g.go = true;
                    g.refused_at_once = true;
                }
                if g.go {
                    g.refused = true;
                    cv.notify_all();
                }
            }
        }
    });
    struct Unhook;
    impl Drop for Unhook {
        fn drop(&mut self) {
            set_test_hook(None);
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    run(
        &rt,
        &server,
        &[
            "CREATE TABLE rc_gap_hot (id int PRIMARY KEY, n int)",
            "CREATE TABLE rc_gap_noise (k int)",
            "INSERT INTO rc_gap_hot VALUES (1, 0), (2, 0), (3, 0)",
        ],
    );
    let dsn = server.dsn();
    let _unhook = Unhook;
    set_test_hook(Some(hook));
    let rows = rt.block_on(async {
        async fn connect(dsn: &str) -> tokio_postgres::Client {
            let (c, conn) = tokio_postgres::connect(dsn, tokio_postgres::NoTls)
                .await
                .expect("connect");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            c
        }
        let mover = connect(&dsn).await;
        let writer = connect(&dsn).await;
        writer
            .batch_execute(&format!(
                "SET default_transaction_isolation = '{writer_isolation}'"
            ))
            .await
            .expect("the writer's isolation level");
        let other = connect(&dsn).await;
        // The mover's block holds row 1.
        mover.batch_execute("BEGIN").await.expect("begin");
        mover
            .batch_execute("UPDATE rc_gap_hot SET n = n + 1 WHERE id = 1")
            .await
            .expect("the mover's first update");
        // A commit to the table: the mover's next statement must read a new
        // snapshot, so its block is moved.
        other
            .batch_execute("UPDATE rc_gap_hot SET n = n + 1 WHERE id = 2")
            .await
            .expect("another session's commit");
        // The writer wants row 1 too: held between its check and its write
        // (holding the store's write lock, so nothing else writes meanwhile).
        stage.0.lock().unwrap().armed = true;
        let sql = writer_sql.to_string();
        let writer_task = tokio::spawn(async move { writer.batch_execute(&sql).await });
        let s = Arc::clone(&stage);
        assert!(
            tokio::task::spawn_blocking(move || wait_until(&s, &|g| g.parked))
                .await
                .unwrap(),
            "the writer never reached its check"
        );
        assert_eq!(
            stage.0.lock().unwrap().refused_at_once,
            writer_isolation != "read committed" && writer_sql.starts_with("BEGIN"),
            "where a writer at {writer_isolation} was held ({writer_sql})"
        );
        let moved = mover
            .batch_execute("UPDATE rc_gap_hot SET n = n + 1 WHERE id = 3")
            .await;
        assert!(
            moved.is_ok(),
            "the mover's block could not be moved: {moved:?}"
        );
        mover.batch_execute("COMMIT").await.expect("commit");
        let written = writer_task.await.expect("writer task");
        if writer_isolation == "read committed" {
            written.expect("the writer's statement runs once the mover has committed");
        } else {
            // PostgreSQL's answer to a REPEATABLE READ writer whose row the
            // mover committed meanwhile.
            let err = written.expect_err("the writer's row changed under its snapshot");
            assert_eq!(
                err.code().map(|c| c.code()),
                Some("40001"),
                "a writer at {writer_isolation} ({writer_sql}): {err:?}"
            );
        }
        let rows = other
            .query("SELECT id, n FROM rc_gap_hot ORDER BY id", &[])
            .await
            .expect("read back");
        rows.iter()
            .map(|r| (r.get::<_, i32>(0), r.get::<_, i32>(1)))
            .collect::<Vec<_>>()
    });
    // Read committed: both updates of row 1 applied (1 + 10), once each.
    // Repeatable read: the writer's was refused, the mover's stands.
    let row_1 = if writer_isolation == "read committed" {
        11
    } else {
        1
    };
    assert_eq!(
        rows,
        vec![(1, row_1), (2, 1), (3, 1)],
        "a writer at {writer_isolation} ({writer_sql})"
    );
    drop(rt);
    server.stop();
}

/// A failed read of the stored comments is the statement's error, never a
/// NULL comment (CI, 2026-11-07: `obj_description` of a commented index
/// answered NULL once on the `pg-oracle` job, and every read on the comment
/// path answered a failure as "no comment"). The fault fails every scan of
/// the index-comment collection in this test's own database, as a
/// WiredTiger `WT_ROLLBACK` would; the other tests in this binary use other
/// databases, so the process-wide fault never reaches them.
/// The tests that install the storage's process-wide test hook, one at a
/// time.
static HOOK_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The table psycopg's `test_copy_table_across` copies between two
/// connections: a serial key and 20 columns.
mod copy_across {
    const TYPES: [&str; 10] = [
        "int4",
        "text",
        "numeric",
        "date",
        "bool",
        "float8",
        "bytea",
        "timestamptz",
        "int8",
        "varchar(40)",
    ];
    const VALUES: [&str; 10] = [
        "{n}",
        "'row {n}'",
        "{n}.25",
        "date '2026-01-01'",
        "true",
        "{n}.5",
        "'\\x00ff'",
        "timestamptz '2026-01-01 00:00:00+00'",
        "{n}00000000000",
        "'v{n}'",
    ];
    const COPY_TEXT: [&str; 10] = [
        "{n}",
        "row {n}",
        "{n}.25",
        "2026-01-01",
        "t",
        "{n}.5",
        "\\\\x00ff",
        "2026-01-01 00:00:00+00",
        "{n}00000000000",
        "v{n}",
    ];

    pub fn create(name: &str) -> String {
        let columns: Vec<String> = (0..20).map(|i| format!("c{i} {}", TYPES[i % 10])).collect();
        format!(
            "CREATE TABLE {name} (id serial PRIMARY KEY, {})",
            columns.join(", ")
        )
    }

    pub fn insert(name: &str, n: usize) -> String {
        let names: Vec<String> = (0..20).map(|i| format!("c{i}")).collect();
        let values: Vec<String> = (0..20)
            .map(|i| VALUES[i % 10].replace("{n}", &n.to_string()))
            .collect();
        format!(
            "INSERT INTO {name} ({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        )
    }

    /// A database of the test's own on `server`, and the DSN to it. The
    /// storage's test hook is process-wide and sees every server's writes,
    /// the ones of a test running beside this one too: a row is this
    /// test's when it is in this database.
    pub fn database(
        rt: &tokio::runtime::Runtime,
        server: &secantus_pg::RunningPgServer,
        name: &str,
    ) -> String {
        super::run(rt, server, &[&format!("CREATE DATABASE {name}")]);
        let address = server.address();
        format!(
            "host={} port={} dbname={name} user=postgres",
            address.ip(),
            address.port()
        )
    }

    /// `rows` rows of the table as `COPY ... FROM STDIN` reads them.
    pub fn copy_text(rows: usize) -> String {
        (1..=rows)
            .map(|n| {
                let mut fields = vec![n.to_string()];
                fields.extend((0..20).map(|i| COPY_TEXT[i % 10].replace("{n}", &n.to_string())));
                fields.join("\t") + "\n"
            })
            .collect()
    }
}

/// psycopg's `test_copy_table_across`, statement for statement: two open
/// transactions, each dropping and creating its own table, 20 rows into
/// the first, then `COPY ... TO STDOUT` of the first fed to `COPY ... FROM
/// STDIN` of the second, twice (the second round drops what the first
/// committed). PostgreSQL never fails it, "since the two transactions write
/// nothing in common": the storage's test hook records every row each
/// writes, and here too they have none in common (RP-268).
///
/// Both COPYs go through the extended protocol, as rust-postgres sends
/// them. The Sync that follows a COPY FROM STDIN's CopyDone was dropped,
/// so the next statement on that connection waited for ever, which this
/// test found.
#[test]
fn a_copy_between_two_open_transactions_writes_no_row_in_common() {
    use futures::{SinkExt, StreamExt};
    use secantus_storage::{set_test_hook, TestPoint};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    let _serial = HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    // Whose statement is running: connection 1 or 2.
    static WHO: AtomicUsize = AtomicUsize::new(0);
    type Seen = Vec<(usize, TestPoint, (String, String, i64))>;
    let seen: Arc<Mutex<Seen>> = Arc::new(Mutex::new(Vec::new()));
    let hook_seen = Arc::clone(&seen);
    const DB: &str = "rp268_rows";
    let hook = Arc::new(move |point: TestPoint, row: &(String, String, i64)| {
        if row.0 != DB {
            return;
        }
        hook_seen.lock().unwrap_or_else(|e| e.into_inner()).push((
            WHO.load(Ordering::SeqCst),
            point,
            row.clone(),
        ));
    });
    struct Unhook;
    impl Drop for Unhook {
        fn drop(&mut self) {
            set_test_hook(None);
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    let dsn = copy_across::database(&rt, &server, DB);
    let _unhook = Unhook;
    set_test_hook(Some(hook));
    rt.block_on(async {
        async fn connect(dsn: &str) -> tokio_postgres::Client {
            let (c, conn) = tokio_postgres::connect(dsn, tokio_postgres::NoTls)
                .await
                .expect("connect");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            c
        }
        for round in 0..2 {
            let (conn1, conn2) = (connect(&dsn).await, connect(&dsn).await);
            let step = |who: usize| WHO.store(who, Ordering::SeqCst);
            step(1);
            let mut first = vec![
                "BEGIN".to_string(),
                "DROP TABLE IF EXISTS copy_src".to_string(),
                copy_across::create("copy_src"),
            ];
            first.extend((0..20).map(|n| copy_across::insert("copy_src", n)));
            for sql in &first {
                conn1
                    .batch_execute(sql)
                    .await
                    .unwrap_or_else(|e| panic!("round {round}: {sql}: {e}"));
            }
            step(2);
            for sql in [
                "BEGIN".to_string(),
                "DROP TABLE IF EXISTS copy_tgt".to_string(),
                copy_across::create("copy_tgt"),
            ] {
                conn2
                    .batch_execute(&sql)
                    .await
                    .unwrap_or_else(|e| panic!("round {round}: {sql}: {e}"));
            }
            // Both run from here to the COPY's end. The COPY out writes
            // nothing itself, but its block may be moved to a new snapshot
            // as it starts, which writes the block's rows again.
            step(3);
            let out = conn1
                .copy_out("COPY copy_src TO STDOUT")
                .await
                .unwrap_or_else(|e| panic!("round {round}: copy out: {e}"));
            let sink = conn2
                .copy_in::<_, bytes::Bytes>("COPY copy_tgt FROM STDIN")
                .await
                .unwrap_or_else(|e| panic!("round {round}: copy in: {e}"));
            let (mut out, mut sink) = (Box::pin(out), Box::pin(sink));
            while let Some(chunk) = out.next().await {
                let chunk = chunk.unwrap_or_else(|e| panic!("round {round}: copy out row: {e}"));
                sink.send(chunk)
                    .await
                    .unwrap_or_else(|e| panic!("round {round}: copy in row: {e}"));
            }
            let copied = sink
                .as_mut()
                .finish()
                .await
                .unwrap_or_else(|e| panic!("round {round}: copy in end: {e}"));
            assert_eq!(copied, 20, "round {round}: rows copied");
            let rows = conn2
                .query("SELECT id FROM copy_tgt ORDER BY id", &[])
                .await
                .unwrap_or_else(|e| panic!("round {round}: select: {e}"));
            assert_eq!(rows.len(), 20, "round {round}: rows read back");
            // psycopg's `async with` leaves the inner connection first.
            step(2);
            conn2.batch_execute("COMMIT").await.expect("commit 2");
            step(1);
            conn1.batch_execute("COMMIT").await.expect("commit 1");
            step(0);
        }
    });
    set_test_hook(None);
    server.stop();

    let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let rows_of = |who: usize| -> std::collections::BTreeSet<(String, String, i64)> {
        seen.iter()
            .filter(|(w, _, _)| *w == who)
            .map(|(_, _, row)| row.clone())
            .collect()
    };
    let (first, second) = (rows_of(1), rows_of(2));
    // Both wrote, and to the same catalogs: the check below is of rows.
    for rows in [&first, &second] {
        assert!(
            rows.iter().any(|(_, coll, _)| coll == "__sql_catalog__"),
            "the hook saw no catalog write: {rows:?}"
        );
    }
    let common: Vec<_> = first.intersection(&second).collect();
    assert!(
        common.is_empty(),
        "rows both transactions wrote: {common:?}"
    );
    let refused: Vec<_> = seen
        .iter()
        .filter(|(_, point, _)| *point == TestPoint::GuardedConflict)
        .collect();
    assert!(refused.is_empty(), "writes turned away: {refused:?}");
}

/// RP-268: all three variants of psycopg's `test_copy_table_across` once
/// failed 40001 (`could not serialize access due to concurrent update`) on
/// a Windows CI runner (2026-10-25, run 40217508289, attempt 1), and never
/// again: not in attempt 2, not in 90 runs under 60 seeds on macOS, not in
/// 5,600 COPY tests under 25 random orders or 500 rounds of this shape on
/// Windows 11 (2026-12-18). PostgreSQL never fails it. One way to that
/// 40001 was found and fixed in batch 82 (a CREATE TABLE of a name another
/// open transaction was creating, `tests/backlog/test_rp_batch82.py`); the
/// test's two connections create different names.
///
/// What is left is forced here (`tasks/plan-final.md`, decision D2 b). Each
/// statement of one connection is held at each of its row writes in turn,
/// between its check of the row and its write (`TestPoint::AfterRowCheck`),
/// while the other connection runs one whole statement of its own, in both
/// directions, over tables that do not exist yet and over committed ones.
/// And each statement's block is moved to a new snapshot as the statement
/// starts (READ COMMITTED's, after a commit it may read) and held between
/// the move's rollback and its replay (`TestPoint::AfterRollback`) while
/// the other connection runs a statement, whose own block is moved too: a
/// move that fails answers this 40001 (`could not move a transaction to a
/// new snapshot`, in the server's log). The entry's third suspect, a
/// transaction WiredTiger rolls back to relieve its cache, is not an
/// interleaving of these two: since then a rollback keeps its reason
/// (`take_write_conflict_cause`), and the server run with
/// `SECANTUS_PG_CONFLICT_LOG` set, as the psycopg gauge runs it, writes
/// the row and the cause of every 40001 to its log.
/// No statement may fail. A failure names the statement held, the write it
/// was held at, the statement run meanwhile, and the error.
#[test]
fn a_copy_between_two_open_transactions_meets_no_conflict_at_any_write() {
    use futures::{SinkExt, StreamExt};
    use secantus_storage::{set_test_hook, TestPoint};
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    let _serial = HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());

    #[derive(Clone, Debug)]
    enum Step {
        Sql(String),
        CopyIn(String, String),
        CopyOut(String),
    }
    async fn run_step(
        client: &tokio_postgres::Client,
        step: &Step,
    ) -> Result<(), tokio_postgres::Error> {
        match step {
            Step::Sql(sql) => client.batch_execute(sql).await,
            Step::CopyIn(sql, data) => {
                let sink = client.copy_in::<str, bytes::Bytes>(sql.as_str()).await?;
                let mut sink = Box::pin(sink);
                sink.send(bytes::Bytes::from(data.clone())).await?;
                sink.as_mut().finish().await.map(|_| ())
            }
            Step::CopyOut(sql) => {
                let mut rows = Box::pin(client.copy_out(sql.as_str()).await?);
                while let Some(chunk) = rows.next().await {
                    chunk?;
                }
                Ok(())
            }
        }
    }
    fn name(step: &Step) -> String {
        let (Step::Sql(sql) | Step::CopyIn(sql, _) | Step::CopyOut(sql)) = step;
        sql.chars().take(40).collect()
    }

    #[derive(Default)]
    struct Stage {
        /// How many more writes pass before one is held.
        arm: Option<usize>,
        /// Hold a block's move instead, between its rollback and its
        /// replay, when its rows are in no WiredTiger transaction.
        moves: bool,
        parked: bool,
        go: bool,
    }
    let stage = Arc::new((Mutex::new(Stage::default()), Condvar::new()));
    let hook_stage = Arc::clone(&stage);
    const DB: &str = "rp268_held";
    let hook = Arc::new(move |point: TestPoint, row: &(String, String, i64)| {
        if row.0 != DB {
            return;
        }
        let (lock, cv) = &*hook_stage;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let wanted = if g.moves {
            TestPoint::AfterRollback
        } else {
            TestPoint::AfterRowCheck
        };
        if point != wanted {
            return;
        }
        match g.arm {
            Some(0) => {
                g.arm = None;
                g.parked = true;
                cv.notify_all();
                // A stuck test fails, it does not hang.
                let deadline = Instant::now() + Duration::from_secs(60);
                while !g.go {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    g = cv
                        .wait_timeout(g, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                g.parked = false;
                g.go = false;
            }
            Some(n) => g.arm = Some(n - 1),
            None => {}
        }
    });
    struct Unhook;
    impl Drop for Unhook {
        fn drop(&mut self) {
            set_test_hook(None);
        }
    }

    let source = vec![
        Step::Sql("DROP TABLE IF EXISTS copy_src".into()),
        Step::Sql(copy_across::create("copy_src")),
        Step::Sql(copy_across::insert("copy_src", 1)),
        Step::CopyOut("COPY copy_src TO STDOUT".into()),
    ];
    let target = vec![
        Step::Sql("DROP TABLE IF EXISTS copy_tgt".into()),
        Step::Sql(copy_across::create("copy_tgt")),
        Step::CopyIn("COPY copy_tgt FROM STDIN".into(), copy_across::copy_text(3)),
        Step::Sql("SELECT * FROM copy_tgt".into()),
    ];

    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    let dsn = copy_across::database(&rt, &server, DB);
    let _unhook = Unhook;
    set_test_hook(Some(hook));
    let (mut failures, mut scenarios, mut held, mut waited) = (Vec::new(), 0, 0, 0);
    let (mut moved, mut ticks) = (0, 0);
    rt.block_on(async {
        async fn connect(dsn: &str) -> Arc<tokio_postgres::Client> {
            let (c, conn) = tokio_postgres::connect(dsn, tokio_postgres::NoTls)
                .await
                .expect("connect");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            Arc::new(c)
        }
        let (conn1, conn2) = (connect(&dsn).await, connect(&dsn).await);
        let conn3 = connect(&dsn).await;
        for committed in [false, true] {
            if committed {
                // The tables stand committed: each DROP is of a real table.
                for sql in [
                    copy_across::create("copy_src"),
                    copy_across::create("copy_tgt"),
                ] {
                    conn1
                        .batch_execute(&sql)
                        .await
                        .expect("the committed table");
                }
            }
            // Whose statement is held: the source's connection, then the
            // target's.
            for (holder, other, held_steps, other_steps) in [
                (&conn1, &conn2, &source, &target),
                (&conn2, &conn1, &target, &source),
            ] {
                for moves in [false, true] {
                    for i in 0..held_steps.len() {
                        for j in 0..other_steps.len() {
                            // The write held: each in turn, until the statement
                            // has no more. Or the statement's move, once.
                            for k in 0.. {
                                scenarios += 1;
                                let what = format!(
                                "committed tables: {committed}; `{}` held at {} {k} while `{}` ran",
                                name(&held_steps[i]),
                                if moves { "its block's move, at row" } else { "write" },
                                name(&other_steps[j]),
                            );
                                for (conn, steps) in
                                    [(holder, &held_steps[..i]), (other, &other_steps[..j])]
                                {
                                    conn.batch_execute("BEGIN").await.expect("begin");
                                    for step in steps {
                                        run_step(conn, step).await.unwrap_or_else(|e| {
                                            panic!("{what}: before it, {step:?}: {e:?}")
                                        });
                                    }
                                }
                                {
                                    let mut g = stage.0.lock().unwrap_or_else(|e| e.into_inner());
                                    *g = Stage {
                                        arm: Some(k),
                                        moves,
                                        ..Stage::default()
                                    };
                                }
                                if moves {
                                    // A commit both blocks' next statements may
                                    // read: each is moved to a new snapshot, its
                                    // writes replayed, as it starts.
                                    ticks += 1;
                                    conn3
                                        .batch_execute(if ticks % 2 == 1 {
                                            "CREATE TABLE rp268_tick (i int)"
                                        } else {
                                            "DROP TABLE rp268_tick"
                                        })
                                        .await
                                        .expect("the commit between statements");
                                }
                                let held_run = tokio::spawn({
                                    let (conn, step) = (Arc::clone(holder), held_steps[i].clone());
                                    async move { run_step(&conn, &step).await }
                                });
                                let parked = loop {
                                    if stage.0.lock().unwrap_or_else(|e| e.into_inner()).parked {
                                        break true;
                                    }
                                    if held_run.is_finished() {
                                        break false;
                                    }
                                    std::thread::sleep(Duration::from_micros(200));
                                };
                                let other_result = if parked {
                                    if moves {
                                        moved += 1;
                                    } else {
                                        held += 1;
                                    }
                                    let other_run = tokio::spawn({
                                        let (conn, step) =
                                            (Arc::clone(other), other_steps[j].clone());
                                        async move { run_step(&conn, &step).await }
                                    });
                                    // One that waits for the held write (a lock
                                    // the writer holds) is let through when the
                                    // write is released: a wait is not a failure.
                                    let deadline = Instant::now() + Duration::from_millis(500);
                                    while !other_run.is_finished() {
                                        if Instant::now() > deadline {
                                            waited += 1;
                                            break;
                                        }
                                        std::thread::sleep(Duration::from_micros(200));
                                    }
                                    {
                                        let (lock, cv) = &*stage;
                                        lock.lock().unwrap_or_else(|e| e.into_inner()).go = true;
                                        cv.notify_all();
                                    }
                                    Some(other_run.await.expect("the other statement's task"))
                                } else {
                                    stage.0.lock().unwrap_or_else(|e| e.into_inner()).arm = None;
                                    None
                                };
                                let held_result =
                                    held_run.await.expect("the held statement's task");
                                for (which, result) in [
                                    ("the held statement", Some(held_result)),
                                    ("the other", other_result),
                                ] {
                                    if let Some(Err(e)) = result {
                                        failures.push(format!("{what}: {which} failed: {e:?}"));
                                    }
                                }
                                for conn in [holder, other] {
                                    conn.batch_execute("ROLLBACK").await.expect("rollback");
                                }
                                if !parked || moves {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if committed {
                conn1
                    .batch_execute("DROP TABLE copy_src, copy_tgt")
                    .await
                    .expect("drop the committed tables");
            }
        }
    });
    set_test_hook(None);
    server.stop();
    eprintln!(
        "{scenarios} scenarios, {held} with a write held, {moved} with a move held, \
         {waited} where the other waited"
    );
    assert!(
        held > 100,
        "only {held} writes were held: the hook is not reached"
    );
    assert!(
        moved >= 6,
        "only {moved} moves were held: no block was moved"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_failed_comment_read_is_an_error_not_a_null() {
    use secantus_storage::{set_read_fault, StorageError, WtError};

    const DB: &str = "comment_fault";
    struct Unfault;
    impl Drop for Unfault {
        fn drop(&mut self) {
            set_read_fault(None);
        }
    }
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fault_armed = Arc::clone(&armed);
    let fault = Arc::new(move |db: &str, coll: &str| {
        (fault_armed.load(std::sync::atomic::Ordering::SeqCst)
            && db == DB
            && coll == "__sql_index_comments__")
            .then(|| {
                StorageError::Wt(WtError {
                    code: -31800,
                    message: "WT_ROLLBACK: injected by the test".into(),
                })
            })
    });

    let dir = TempDir::new().expect("tempdir");
    let storage = Storage::open(dir.path().to_str().expect("utf-8 home")).expect("open storage");
    let databases = Arc::new(DatabaseRegistry::new("postgres", vec![DB.to_string()]));
    let mut server = bind("127.0.0.1:0", storage, databases).expect("bind");
    let a = server.address();
    let dsn = format!(
        "host={} port={} dbname={DB} user=postgres",
        a.ip(),
        a.port()
    );
    let _unfault = Unfault;
    set_read_fault(Some(fault));
    let rt = Runtime::new().expect("runtime");
    rt.block_on(async {
        let (client, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
            .await
            .expect("connect");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        client
            .batch_execute(
                "CREATE TABLE cf (id int PRIMARY KEY, d int);
                 CREATE INDEX cf_d_ix ON cf (d);
                 COMMENT ON INDEX cf_d_ix IS 'ix comment'",
            )
            .await
            .expect("setup");
        let comment = "SELECT obj_description('cf_d_ix'::regclass, 'pg_class')";
        let described = "SELECT description FROM pg_description \
                         WHERE objoid = 'cf_d_ix'::regclass";
        let read = |sql: &'static str| {
            let client = &client;
            async move {
                client
                    .query_one(sql, &[])
                    .await
                    .map(|r| r.get::<_, Option<String>>(0))
            }
        };
        assert_eq!(
            read(comment).await.expect("unfaulted").as_deref(),
            Some("ix comment")
        );

        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        // A catalog change, so the next statement publishes the comments
        // afresh (and reads them under the fault).
        client
            .batch_execute("CREATE TABLE cf_bump (k int)")
            .await
            .expect("a statement that reads no comment is not failed");
        for sql in [comment, described] {
            let err = read(sql)
                .await
                .expect_err("a failed comment read must be an error, not NULL");
            let db = err.as_db_error().expect("a server error");
            assert_eq!(db.code().code(), "XX000", "{sql}: {db:?}");
            assert!(
                db.message().contains("could not read the index comments")
                    && db.message().contains("WT_ROLLBACK: injected by the test"),
                "{sql}: the error names its cause: {}",
                db.message()
            );
        }

        // The failed publication was not recorded as current: with the
        // fault gone, the same catalog version reads the comment.
        armed.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            read(comment).await.expect("unfaulted").as_deref(),
            Some("ix comment")
        );
        assert_eq!(
            read(described).await.expect("unfaulted").as_deref(),
            Some("ix comment")
        );
    });
    server.stop();
}

// Retired at storage-model phase 8: `an_index_comment_recorded_under_its_name_survives_a_rename`
// forged a comment under an index's NAME, as the server
// kept index comments before RP-923 keyed them by oid (2026-11-13), and
// checked a rename moved it. A store that old is in the layout the format
// check refuses (format 10 only, since 2026-11-19), and every comment this
// build records is keyed by oid, so the legacy key and its rekey are gone.
