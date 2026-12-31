//! Opening a store again: after a clean close and after a kill, over a Unix
//! socket the caller made, in a process [`secantus_pg::prepare`]d ahead.

use std::io::BufRead;
use std::process::{Command, Stdio};

use secantus_pg::PgServer;
use tokio::runtime::Runtime;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

fn builder(store: &std::path::Path) -> secantus_pg::PgBuilder {
    PgServer::builder()
        .storage_path(store)
        .preallocate_log(false)
}

/// Run `body` with a client connected by `dsn`.
fn with<T>(rt: &Runtime, dsn: &str, body: impl AsyncFnOnce(&Client) -> T) -> T {
    rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(dsn, NoTls).await.expect("connect");
        let connection = tokio::spawn(connection);
        let out = body(&client).await;
        drop(client);
        let _ = connection.await;
        out
    })
}

/// The rows of `sql`, each as its text columns joined by `|`.
async fn rows(client: &Client, sql: &str) -> Vec<String> {
    client
        .simple_query(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .iter()
        .filter_map(|m| match m {
            SimpleQueryMessage::Row(r) => Some(
                (0..r.len())
                    .map(|i| r.get(i).unwrap_or("NULL"))
                    .collect::<Vec<_>>()
                    .join("|"),
            ),
            _ => None,
        })
        .collect()
}

/// What the last close of `store` noted (`Storage::set_close_note`). Opens
/// and closes the store, which leaves no note behind.
fn close_note(store: &std::path::Path) -> Option<String> {
    let storage = secantus_pg::open_storage(store.to_str().unwrap()).unwrap();
    let note = storage.open_record().close_note.clone();
    storage.close().unwrap();
    note
}

/// A process killed with SIGKILL while it serves: every transaction it had
/// acknowledged is there when the store is opened again, an uncommitted one
/// is not, and an expression index answers as the table does. A clean close
/// tells the next open that expression-index rows are current; a kill does
/// not.
#[test]
fn committed_transactions_survive_a_kill() {
    const CHILD: &str = "SECANTUS_PG_WAKE_KILL_CHILD";
    if let Ok(store) = std::env::var(CHILD) {
        let server = builder(store.as_ref()).start().unwrap();
        println!("\nserving {}", server.dsn());
        loop {
            std::thread::park();
        }
    }
    let rt = Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let server = builder(&store).start().unwrap();
    with(&rt, &server.dsn(), async |c| {
        c.batch_execute(
            "CREATE TABLE t (id int PRIMARY KEY, s text);
             CREATE INDEX t_lower ON t (lower(s));
             INSERT INTO t VALUES (0, 'Zero')",
        )
        .await
        .unwrap();
    });
    server.close().unwrap();
    let note = close_note(&store).expect("a clean close leaves a note");
    assert!(note.starts_with("secantus-pg "), "{note}");
    assert_eq!(close_note(&store), None);

    for round in 1..=2 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "committed_transactions_survive_a_kill",
                "--nocapture",
            ])
            .env(CHILD, &store)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let dsn = std::io::BufReader::new(child.stdout.take().unwrap())
            .lines()
            .find_map(|l| l.unwrap().strip_prefix("serving ").map(str::to_string))
            .expect("the child serves");
        with(&rt, &dsn, async |c| {
            c.batch_execute(&format!(
                "INSERT INTO t SELECT {round}000 + i, 'Row' || i FROM generate_series(1, 100) i"
            ))
            .await
            .unwrap();
            // Its place on the table's page is not another row's.
            assert_eq!(
                rows(c, "SELECT count(*) = count(DISTINCT ctid) FROM t").await,
                ["t"]
            );
            c.batch_execute(
                "CREATE TEMP TABLE passing (i int); CREATE TYPE pg_temp.mood AS ENUM ('ok');
                 BEGIN; INSERT INTO t VALUES (-1, 'Lost')",
            )
            .await
            .unwrap();
            // SIGKILL: no destructor, no close, no flush.
            child.kill().unwrap();
            child.wait().unwrap();
        });
    }
    // The note of a close before the kills is not found again.
    let server = builder(&store).start().unwrap();
    let after = async |c: &Client| {
        assert_eq!(rows(c, "SELECT count(*), min(id) FROM t").await, ["201|0"]);
        assert_eq!(rows(c, "SELECT count(DISTINCT ctid) FROM t").await, ["201"]);
        assert_eq!(
            rows(c, "SELECT id FROM t WHERE lower(s) = 'row7' ORDER BY id").await,
            ["1007", "2007"]
        );
    };
    with(&rt, &server.dsn(), after);
    with(&rt, &server.dsn(), async |c| {
        // Nor what the killed sessions had for themselves.
        for (catalog, name) in [("class", "rel"), ("type", "typ")] {
            let left = format!(
                "SELECT count(*) FROM pg_{catalog} WHERE {name}name IN ('passing', 'mood')"
            );
            assert_eq!(rows(c, &left).await, ["0"]);
        }
        // A crash leaves no statistics.
        let counted = "SELECT n_tup_ins FROM pg_stat_user_tables WHERE relname = 't'";
        assert_eq!(rows(c, counted).await, ["0"]);
    });
    server.close().unwrap();
    // Cleanly closed: the same answers from the rows as they were left.
    let server = builder(&store).start().unwrap();
    with(&rt, &server.dsn(), after);
    server.close().unwrap();
}

/// A table's pages are kept through a clean stop, whatever its last
/// transactions did: rows go where they would have gone without one.
#[test]
fn a_clean_stop_leaves_every_row_its_place() {
    let steps = [
        "CREATE TABLE t (id int PRIMARY KEY, s text) WITH (autovacuum_enabled = false);
         CREATE TABLE u (id int) WITH (autovacuum_enabled = false)",
        "INSERT INTO t SELECT i, repeat('x', 90) FROM generate_series(1, 200) i",
        "DELETE FROM t WHERE id % 3 = 0",
        "BEGIN; INSERT INTO t SELECT i, 'gone' FROM generate_series(300, 340) i; ROLLBACK",
        "BEGIN; DELETE FROM t WHERE id < 50; ROLLBACK",
        "INSERT INTO u VALUES (1), (2); DELETE FROM u WHERE id = 1",
        "UPDATE t SET s = 'short' WHERE id % 5 = 0",
        "VACUUM t",
        "INSERT INTO t SELECT i, repeat('y', 90) FROM generate_series(400, 460) i",
        "VACUUM u",
        "INSERT INTO u VALUES (3), (4)",
        "TRUNCATE t; INSERT INTO t VALUES (1, 'one')",
    ];
    let rt = Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut answers = Vec::new();
    for restarts in [false, true] {
        let store = dir.path().join(restarts.to_string());
        let mut server = builder(&store).start().unwrap();
        let mut seen = Vec::new();
        for step in steps {
            with(&rt, &server.dsn(), async |c| {
                c.batch_execute(step).await.unwrap();
            });
            if restarts {
                server.close().unwrap();
                server = builder(&store).start().unwrap();
            }
            // Asked by another connection: a restart loses the page the
            // last one was filling, as its end does.
            with(&rt, &server.dsn(), async |c| {
                for ask in [
                    "SELECT ctid, id FROM t ORDER BY ctid",
                    "SELECT ctid, id FROM u ORDER BY ctid",
                    "SELECT pg_relation_size('t'), pg_relation_size('u'), \
                     pg_relation_size('t_pkey')",
                ] {
                    seen.push((step, rows(c, ask).await));
                }
            });
        }
        server.close().unwrap();
        // So are its statistics, from the first row on.
        let server = builder(&store).start().unwrap();
        with(&rt, &server.dsn(), async |c| {
            let counted = "SELECT n_tup_ins, n_tup_del FROM pg_stat_user_tables \
                           WHERE relname = 't'";
            assert_eq!(rows(c, counted).await, ["303|99"]);
        });
        server.close().unwrap();
        answers.push(seen);
    }
    for (kept, restarted) in answers[0].iter().zip(&answers[1]) {
        assert_eq!(kept, restarted);
    }
}

/// The pages kept of an index are not taken for the index's when a DROP that
/// was rolled back lost what had been done to them since.
#[test]
fn an_index_kept_through_a_rolled_back_drop_has_its_rows() {
    let rt = Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let size = "SELECT pg_relation_size('t_pkey')";
    let run = |sql: &str| {
        let server = builder(dir.path()).start().unwrap();
        let size = with(&rt, &server.dsn(), async |c| {
            c.batch_execute(sql).await.unwrap();
            rows(c, size).await
        });
        server.close().unwrap();
        size
    };
    let small = run("CREATE TABLE t (id int PRIMARY KEY); INSERT INTO t VALUES (1)");
    assert_eq!(small, ["16384"]);
    // Not asked of its size after the DROP, which would make the pages anew.
    let server = builder(dir.path()).start().unwrap();
    with(&rt, &server.dsn(), async |c| {
        for sql in [
            "INSERT INTO t SELECT generate_series(2, 5000)",
            "BEGIN; DROP TABLE t; ROLLBACK",
        ] {
            c.batch_execute(sql).await.unwrap();
        }
    });
    server.close().unwrap();
    for _ in 0..2 {
        let grown: i64 = run("SELECT")[0].parse().unwrap();
        assert!(grown >= 5000 * 20, "{grown}");
    }
}

/// A store made with a preallocated log, opened with one that is not: from
/// the second such open on, there is no preallocated file left to read.
#[test]
fn a_store_leaves_its_preallocated_log_behind() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let log = || -> u64 {
        std::fs::read_dir(store.join("journal"))
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("WiredTigerLog.")
            })
            .map(|e| e.metadata().unwrap().len())
            .sum()
    };
    builder(&store)
        .preallocate_log(true)
        .start()
        .unwrap()
        .close()
        .unwrap();
    for _ in 0..2 {
        builder(&store).start().unwrap().close().unwrap();
    }
    assert!(log() < 1 << 20, "{} bytes of log", log());
}

/// `prepare` serves a store of its own; the ones opened after it have
/// nothing of it, and it may be called again at any time.
#[test]
fn a_prepared_process_opens_stores_that_know_nothing_of_it() {
    // In a process of its own: the start time asked for below is that of a
    // process's first server, which must not be another test's.
    const CHILD: &str = "SECANTUS_PG_WAKE_PREPARED_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let ran = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_prepared_process_opens_stores_that_know_nothing_of_it",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&ran.stdout);
        assert!(
            ran.status.success() && said.contains("1 passed"),
            "{said}{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        return;
    }
    let rt = Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    secantus_pg::prepare().unwrap();
    let prepared = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    for name in ["a", "b"] {
        let server = builder(&dir.path().join(name)).start().unwrap();
        secantus_pg::prepare().unwrap();
        with(&rt, &server.dsn(), async |c| {
            assert_eq!(
                rows(c, "SELECT to_regclass('prepared') IS NULL").await,
                ["t"]
            );
            assert_eq!(
                rows(
                    c,
                    "SELECT count(*) FROM pg_class WHERE relname LIKE 'prepared%'"
                )
                .await,
                ["0"]
            );
            // A type made in this store alone.
            c.batch_execute(&format!("CREATE TYPE only_{name} AS ENUM ('x')"))
                .await
                .unwrap();
            assert_eq!(
                rows(c, "SELECT typname FROM pg_type WHERE typname LIKE 'only%'").await,
                [format!("only_{name}")]
            );
            // The server started when it did, not when the process was
            // prepared.
            assert_eq!(
                rows(
                    c,
                    &format!(
                        "SELECT extract(epoch FROM pg_postmaster_start_time()) * 1000 \
                         >= {prepared}, pg_typeof(pg_postmaster_start_time())"
                    )
                )
                .await,
                ["t|timestamp with time zone"]
            );
        });
        server.close().unwrap();
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;

    /// The caller's socket is served, with no TCP port bound beside it; a
    /// client that connected before the server started is answered; and the
    /// socket outlives the server, for the next one to serve.
    #[test]
    fn a_callers_unix_socket_is_served_by_one_server_after_another() {
        let rt = Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        // libpq's name for port 5432's socket.
        let path = dir.path().join(".s.PGSQL.5432");
        let listener = Arc::new(UnixListener::bind(&path).unwrap());
        let dsn = format!(
            "host={} user=postgres dbname=postgres",
            dir.path().display()
        );
        for round in 0..2 {
            // Queued in the backlog: nothing serves the socket yet. libpq
            // asks for neither TLS nor GSS on a Unix socket; PostgreSQL
            // refuses both there and goes on to the startup message.
            let mut early = UnixStream::connect(&path).unwrap();
            early
                .write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])
                .unwrap();
            let server = builder(&dir.path().join("store"))
                .unix_listener(listener.clone())
                .start()
                .unwrap();
            assert_eq!(server.port(), 5432);
            let mut answer = [0u8; 1];
            early.read_exact(&mut answer).unwrap();
            assert_eq!(&answer, b"N");
            drop(early);
            with(&rt, &dsn, async |c| {
                c.batch_execute("CREATE TABLE IF NOT EXISTS t (i int)")
                    .await
                    .unwrap();
                assert_eq!(rows(c, "SELECT count(*) FROM t").await, [round.to_string()]);
                c.batch_execute("INSERT INTO t VALUES (1)").await.unwrap();
                // As PostgreSQL answers a client of its Unix socket.
                assert_eq!(
                    rows(
                        c,
                        "SELECT inet_client_addr(), inet_client_port(), inet_server_addr(), \
                         inet_server_port()"
                    )
                    .await,
                    ["NULL|NULL|NULL|NULL"]
                );
                assert_eq!(
                    rows(
                        c,
                        "SELECT client_addr, client_port FROM pg_stat_activity \
                         WHERE pid = pg_backend_pid()"
                    )
                    .await,
                    ["NULL|-1"]
                );
            });
            server.close().unwrap();
            assert!(path.exists(), "the server removed a socket it did not make");
        }
    }
}
