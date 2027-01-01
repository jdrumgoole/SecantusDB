//! PostgreSQL 15.20's answers to the statements in `recorded_answers/*.sql`:
//! the columns' names, types and modifiers, the rows, and the errors.
//!
//! A file's answers are written by `tools/probes/pg_record_answers.py`, which
//! says how they read. Most statements are what `pg_random_queries.py` and
//! `pg_random_ddl.py` found answered wrongly, cut down to the part that was.

use std::sync::Arc;

use secantus_pg::{bind, DatabaseRegistry, RunningPgServer};
use secantus_storage::Storage;
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio_postgres::{Client, SimpleQueryMessage};

fn start(home: &std::path::Path) -> RunningPgServer {
    let storage = Storage::open(home.to_str().expect("utf-8 home")).expect("open storage");
    let databases = Arc::new(DatabaseRegistry::new("postgres", Vec::new()));
    bind("127.0.0.1:0", storage, databases).expect("bind")
}

fn failed(e: &tokio_postgres::Error, sql: &str) -> Vec<String> {
    let e = e.as_db_error().unwrap_or_else(|| panic!("{sql}: {e}"));
    vec![format!("--! {} {}", e.code().code(), e.message())]
}

/// `sql`'s answer as the lines a file has it in.
async fn answer(client: &Client, sql: &str) -> Vec<String> {
    let sql = sql.trim_end().trim_end_matches(';');
    let columns = match client.prepare(sql).await {
        Ok(s) => s
            .columns()
            .iter()
            .map(|c| match c.type_modifier() {
                m if m >= 0 => format!("{} {}({m})", c.name(), c.type_().name()),
                _ => format!("{} {}", c.name(), c.type_().name()),
            })
            .collect::<Vec<_>>()
            .join(", "),
        Err(e) => return failed(&e, sql),
    };
    let messages = match client.simple_query(sql).await {
        Ok(m) => m,
        Err(e) => return failed(&e, sql),
    };
    let mut lines = Vec::new();
    if !columns.is_empty() {
        lines.push(format!("--: {columns}"));
    }
    for m in &messages {
        if let SimpleQueryMessage::Row(r) = m {
            let row: Vec<&str> = (0..r.len()).map(|i| r.get(i).unwrap_or("~")).collect();
            lines.push(format!("--| {}", row.join(" | ")));
        }
    }
    lines
}

/// Runs a file's statements on a new server; every one must answer as the
/// file says, in the file's order where the statement has an ORDER BY.
fn answers_as_recorded(name: &str) {
    let path = format!(
        "{}/tests/recorded_answers/{name}.sql",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut statements: Vec<(&str, Vec<String>)> = Vec::new();
    for line in text.lines() {
        if ["--:", "--|", "--!"].iter().any(|m| line.starts_with(m)) {
            let (_, want) = statements
                .last_mut()
                .expect("an answer follows a statement");
            want.push(line.to_string());
        } else if !line.trim().is_empty() && !line.starts_with("--") {
            statements.push((line, Vec::new()));
        }
    }
    assert!(!statements.is_empty(), "{path} has no statement");
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let wrong = Runtime::new().expect("runtime").block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
            .await
            .expect("connect");
        let connection = tokio::spawn(connection);
        let mut wrong = Vec::new();
        for (sql, mut want) in statements {
            let mut got = answer(&client, sql).await;
            if !sql.to_lowercase().contains("order by") {
                got.sort();
                want.sort();
            }
            if got != want {
                wrong.push(format!("{sql}\n  got  {got:#?}\n  want {want:#?}"));
            }
        }
        drop(client);
        connection.await.expect("join").expect("connection");
        wrong
    });
    server.stop();
    assert!(
        wrong.is_empty(),
        "{} differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// What the random queries found.
#[test]
fn random_queries() {
    answers_as_recorded("random_queries");
}

/// `exprTypmod`, for every type that has modifiers.
#[test]
fn type_modifiers() {
    answers_as_recorded("type_modifiers");
}

#[test]
fn time_zones() {
    answers_as_recorded("time_zones");
}

#[test]
fn ctid() {
    answers_as_recorded("ctid");
}

#[test]
fn sequences() {
    answers_as_recorded("sequences");
}

#[test]
fn partition_indexes() {
    answers_as_recorded("partition_indexes");
}

#[test]
fn data_modifying_with() {
    answers_as_recorded("data_modifying_with");
}

/// What `ALTER COLUMN TYPE` refuses of a column something else reads.
#[test]
fn alter_type() {
    answers_as_recorded("alter_type");
}
