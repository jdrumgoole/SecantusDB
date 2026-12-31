//! `CREATE EXTENSION vector`: pgvector's type, operators and exact search.
//!
//! `vector/type.sql`, `hnsw.sql` and `plans.sql` hold one statement a line and the
//! `.out` beside each what PostgreSQL 16 with pgvector 0.6.0 answers each, rows, SQLSTATE, message,
//! detail, hint and position. To record it again, name that server:
//! `VECTOR_REFERENCE="host=127.0.0.1 port=5416 user=postgres dbname=empty"
//! cargo test --test vector`.

use futures::{pin_mut, SinkExt, StreamExt, TryStreamExt};
use secantus_pg::PgServer;
use tokio::runtime::Runtime;
use tokio_postgres::binary_copy::{BinaryCopyInWriter, BinaryCopyOutStream};
use tokio_postgres::types::{FromSql, IsNull, ToSql, Type};
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

async fn connect(dsn: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(dsn, NoTls).await.expect("connect");
    tokio::spawn(connection);
    client
}

/// What a client sees of each statement of `sql`, one session's.
async fn transcript(client: &Client, sql: &str) -> String {
    let mut out = String::new();
    for line in sql.lines() {
        out.push_str(line);
        out.push('\n');
        if line.is_empty() || line.starts_with("--") {
            continue;
        }
        match client.simple_query(line).await {
            Ok(messages) => {
                for m in messages {
                    let SimpleQueryMessage::Row(row) = m else {
                        continue;
                    };
                    let cells: Vec<&str> = (0..row.len())
                        .map(|i| row.get(i).unwrap_or("NULL"))
                        .collect();
                    out.push_str(&format!("  {}\n", cells.join(" | ")));
                }
            }
            Err(e) => {
                let db = e.as_db_error().unwrap_or_else(|| panic!("{line}: {e}"));
                let mut say = |label: &str, text: Option<&str>| {
                    for l in text.unwrap_or_default().lines() {
                        out.push_str(&format!("  {label}: {l}\n"));
                    }
                };
                say(db.code().code(), Some(db.message()));
                say("detail", db.detail());
                say("hint", db.hint());
                if let Some(tokio_postgres::error::ErrorPosition::Original(at)) = db.position() {
                    say("position", Some(&at.to_string()));
                }
            }
        }
    }
    out
}

#[test]
fn it_answers_as_pgvector_does() {
    compare(
        "type",
        include_str!("vector/type.sql"),
        include_str!("vector/type.out"),
    );
}

#[test]
fn an_hnsw_index_answers_as_pgvectors_does() {
    compare(
        "hnsw",
        include_str!("vector/hnsw.sql"),
        include_str!("vector/hnsw.out"),
    );
}

#[test]
fn searches_are_planned_as_postgresql_plans_them() {
    compare(
        "plans",
        include_str!("vector/plans.sql"),
        include_str!("vector/plans.out"),
    );
}

fn compare(name: &str, sql: &str, out: &str) {
    let rt = Runtime::new().expect("runtime");
    if let Ok(reference) = std::env::var("VECTOR_REFERENCE") {
        let got = rt.block_on(async { transcript(&connect(&reference).await, sql).await });
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vector");
        std::fs::write(format!("{dir}/{name}.out"), got).expect("write the recording");
        return;
    }
    let server = PgServer::builder().start().expect("start");
    let got = rt.block_on(async { transcript(&connect(&server.dsn()).await, sql).await });
    // The first statement that differs, with its answers.
    let blocks = |text: &str| -> Vec<String> {
        let mut all: Vec<String> = Vec::new();
        for l in text.lines() {
            match (l.starts_with("  "), all.last_mut()) {
                (true, Some(last)) => last.push_str(&format!("\n{l}")),
                _ => all.push(l.to_string()),
            }
        }
        all
    };
    let differing: Vec<String> = blocks(&got)
        .iter()
        .zip(blocks(out))
        .filter(|(got, want)| **got != *want)
        .map(|(got, want)| format!("{got}\n-- where pgvector answers\n{want}"))
        .collect();
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
    assert_eq!(got, out);
}

/// `vector` as the wire carries it in the binary format: int16 dimensions,
/// int16 zero, then each element a big-endian float4.
#[derive(Debug, PartialEq, Clone)]
struct Vector(Vec<f32>);

type Boxed = Box<dyn std::error::Error + Sync + Send>;

impl ToSql for Vector {
    fn to_sql(&self, _: &Type, out: &mut bytes::BytesMut) -> Result<IsNull, Boxed> {
        out.extend_from_slice(&(self.0.len() as i16).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        for x in &self.0 {
            out.extend_from_slice(&x.to_be_bytes());
        }
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        ty.name() == "vector"
    }
    tokio_postgres::types::to_sql_checked!();
}

impl<'a> FromSql<'a> for Vector {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Boxed> {
        assert_eq!(
            raw[..4],
            [&((raw.len() / 4 - 1) as i16).to_be_bytes()[..], &[0, 0]].concat()
        );
        Ok(Vector(
            raw[4..]
                .as_chunks()
                .0
                .iter()
                .map(|e| f32::from_be_bytes(*e))
                .collect(),
        ))
    }
    fn accepts(ty: &Type) -> bool {
        ty.name() == "vector"
    }
}

fn v(x: &[f32]) -> Vector {
    Vector(x.to_vec())
}

#[test]
fn it_binds_and_returns_binary_vectors() {
    let server = PgServer::builder().start().expect("start");
    Runtime::new().expect("runtime").block_on(async {
        let c = connect(&server.dsn()).await;
        c.batch_execute(
            "create extension vector; \
             create table t (id int primary key, v vector(3), a vector[])",
        )
        .await
        .expect("create");
        let put = "insert into t values ($1, $2, $3)";
        for (id, x) in [
            (1, [1.0, 2.0, 3.0]),
            (2, [3.0, 4.0, 0.5]),
            (3, [-1.0, 0.0, 9.0]),
        ] {
            let list = vec![v(&x), v(&[1.5])];
            c.execute(put, &[&id, &v(&x), &list]).await.expect("insert");
        }
        let rows = c
            .query(
                "select id, v, a from t order by v <-> $1 limit 2",
                &[&v(&[3.0, 4.0, 0.0])],
            )
            .await
            .expect("search");
        let got: Vec<(i32, Vector, Vec<Vector>)> = rows
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect();
        assert_eq!(
            got,
            [
                (2, v(&[3.0, 4.0, 0.5]), vec![v(&[3.0, 4.0, 0.5]), v(&[1.5])]),
                (1, v(&[1.0, 2.0, 3.0]), vec![v(&[1.0, 2.0, 3.0]), v(&[1.5])]),
            ]
        );
        let grouped = c
            .query(
                "select id % 2, avg(v), sum(v) from t group by 1 order by 1",
                &[],
            )
            .await
            .expect("aggregate");
        assert_eq!(grouped[1].get::<_, Vector>(1), v(&[0.0, 1.0, 6.0]));
        assert_eq!(grouped[1].get::<_, Vector>(2), v(&[0.0, 2.0, 12.0]));

        // What `vector_recv` and the column's modifier refuse.
        let refused = |x: Vector| {
            let c = &c;
            async move {
                let list: Vec<Vector> = Vec::new();
                let e = c.execute(put, &[&9, &x, &list]).await.expect_err("refused");
                let db = e.as_db_error().expect("a server error");
                (db.code().code().to_string(), db.message().to_string())
            }
        };
        for (x, code, message) in [
            (v(&[1.0, 2.0]), "22000", "expected 3 dimensions, not 2"),
            (v(&[]), "22000", "vector must have at least 1 dimension"),
            (
                v(&[1.0, f32::NAN, 1.0]),
                "22000",
                "NaN not allowed in vector",
            ),
            (
                v(&[1.0, f32::INFINITY, 1.0]),
                "22000",
                "infinite value not allowed in vector",
            ),
        ] {
            assert_eq!(refused(x).await, (code.to_string(), message.to_string()));
        }
    });
}

#[test]
fn it_copies_in_both_formats() {
    let server = PgServer::builder().start().expect("start");
    Runtime::new().expect("runtime").block_on(async {
        let c = connect(&server.dsn()).await;
        c.batch_execute("create extension vector; create table t (id int, v vector(2))")
            .await
            .expect("create");
        let types: Vec<Type> = c
            .prepare("select id, v from t")
            .await
            .expect("prepare")
            .columns()
            .iter()
            .map(|c| c.type_().clone())
            .collect();
        let sink = c
            .copy_in("copy t from stdin (format binary)")
            .await
            .expect("copy in");
        let writer = BinaryCopyInWriter::new(sink, &types);
        pin_mut!(writer);
        for i in 0..100 {
            let x = v(&[i as f32, 0.25]);
            writer.as_mut().write(&[&i, &x]).await.expect("a row");
        }
        assert_eq!(writer.finish().await.expect("finish"), 100);

        let sink = c.copy_in("copy t from stdin").await.expect("copy in");
        pin_mut!(sink);
        sink.send(bytes::Bytes::from_static(b"100\t[100,0.25]\n101\t\\N\n"))
            .await
            .expect("rows");
        assert_eq!(sink.finish().await.expect("finish"), 2);

        let out = c
            .copy_out("copy t to stdout (format binary)")
            .await
            .expect("copy out");
        let rows: Vec<_> = BinaryCopyOutStream::new(out, &types)
            .try_collect()
            .await
            .expect("rows out");
        assert_eq!(rows.len(), 102);
        for (i, r) in rows.iter().enumerate().take(101) {
            assert_eq!(r.get::<Vector>(1), v(&[i as f32, 0.25]));
        }
        assert_eq!(rows[101].get::<Option<Vector>>(1), None);

        let out = c.copy_out("copy t to stdout").await.expect("copy out");
        pin_mut!(out);
        let mut text = Vec::new();
        while let Some(chunk) = out.next().await {
            text.extend_from_slice(&chunk.expect("a chunk"));
        }
        let text = String::from_utf8(text).expect("text");
        assert!(text.starts_with("0\t[0,0.25]\n1\t[1,0.25]\n"), "{text}");
        assert!(text.ends_with("100\t[100,0.25]\n101\t\\N\n"), "{text}");
    });
}

/// A sort too large for memory compares its runs' vectors as one in memory
/// does, and refuses two of different dimensions as it does.
#[test]
fn a_large_sort_orders_vectors_and_refuses_mixed_dimensions() {
    let server = PgServer::builder().start().expect("start");
    Runtime::new().expect("runtime").block_on(async {
        let c = connect(&server.dsn()).await;
        c.batch_execute(
            "create extension vector; create table t (id int, v vector); \
             insert into t select i, array[(i * 7919) % 20000, i]::vector \
             from generate_series(0, 19999) i; set work_mem = '64kB'",
        )
        .await
        .expect("create");
        let ordered = c
            .query("select v from t order by v", &[])
            .await
            .expect("sorted");
        let first: Vec<f32> = ordered.iter().map(|r| r.get::<_, Vector>(0).0[0]).collect();
        assert_eq!(first, (0..20000).map(|i| i as f32).collect::<Vec<_>>());
        c.batch_execute("insert into t values (20000, '[1]')")
            .await
            .expect("insert");
        let e = c
            .query("select v from t order by v", &[])
            .await
            .expect_err("mixed");
        let db = e.as_db_error().expect("a server error");
        assert_eq!(db.code().code(), "22000");
        assert!(
            db.message().starts_with("different vector dimensions "),
            "{}",
            db.message()
        );
    });
}

#[test]
fn the_extension_and_its_vectors_survive_a_restart() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let rt = Runtime::new().expect("runtime");
    let start = || {
        PgServer::builder()
            .storage_path(dir.path())
            .start()
            .expect("start")
    };
    {
        let server = start();
        rt.block_on(async {
            let c = connect(&server.dsn()).await;
            c.batch_execute(
                "create extension vector; create table t (id int, v vector(2) unique); \
                 insert into t values (1, '[1,2]'), (2, '[3,4]')",
            )
            .await
            .expect("create");
        });
    }
    let server = start();
    rt.block_on(async {
        let c = connect(&server.dsn()).await;
        let row = c
            .query_one(
                "select id, v from t order by v <=> $1 limit 1",
                &[&v(&[1.0, 2.0])],
            )
            .await
            .expect("search");
        assert_eq!(
            (row.get::<_, i32>(0), row.get::<_, Vector>(1)),
            (1, v(&[1.0, 2.0]))
        );
        let e = c
            .execute("insert into t values (3, '[3,4]')", &[])
            .await
            .expect_err("a duplicate");
        assert_eq!(e.code().map(|c| c.code()), Some("23505"));
    });
}

/// An autovacuum worker, which no client has told what types the database has,
/// vacuums and analyzes a table with an index on an expression over vectors.
#[test]
fn autovacuum_takes_a_table_indexed_by_an_expression_over_vectors() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let rt = Runtime::new().expect("runtime");
    let server = PgServer::builder()
        .storage_path(dir.path())
        .start()
        .expect("start");
    rt.block_on(async {
        let c = connect(&server.dsn()).await;
        for sql in [
            "create extension vector",
            "create table t (id int primary key, v vector(2), w vector(2))",
            "create index on t using hnsw (((v + w)::vector(2)) vector_l2_ops)",
            "insert into t select i, array[i, 1]::vector, array[1, i]::vector \
             from generate_series(1, 500) i",
            "delete from t where id > 100",
            "alter system set autovacuum_naptime = '1s'",
            "select pg_reload_conf()",
        ] {
            c.batch_execute(sql).await.expect(sql);
        }
        let done = "select autovacuum_count > 0 and autoanalyze_count > 0 \
                    from pg_stat_user_tables where relname = 't'";
        for _ in 0..300 {
            if c.query_one(done, &[]).await.expect("statistics").get(0) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        panic!("no autovacuum in a minute");
    });
}

/// One prepared search, its plan kept between runs (`plan_cache`), run for
/// other vectors and limits, by its index and after the index has gone.
#[test]
fn a_prepared_search_answers_for_each_vector() {
    let server = PgServer::builder().start().expect("start");
    Runtime::new().expect("runtime").block_on(async {
        let c = connect(&server.dsn()).await;
        c.batch_execute(
            "create extension vector; create table t (id int primary key, cat int, v vector(3)); \
             insert into t select i, i % 3, \
                 array[i * 7919 % 1013, i * 104729 % 1031, i * 1299 % 1069]::vector \
             from generate_series(1, 2000) i; \
             create index tv on t using hnsw (v vector_l2_ops); analyze t; \
             set hnsw.ef_search = 200",
        )
        .await
        .expect("create");
        let near = "select id, v <-> $1 as d from t where cat = $2 order by v <-> $1 limit $3";
        let texts = "select id from t where cat = $2 order by v <-> $1::text::vector limit $3";
        let near = c.prepare(near).await.expect("prepare");
        let texts = c.prepare(texts).await.expect("prepare");
        // The same without the index.
        let exact = c
            .prepare("select id from t where cat = $2 order by (v <-> $1) + 0 limit $3")
            .await
            .expect("prepare");
        let ids = |rows: Vec<tokio_postgres::Row>| -> Vec<i32> {
            rows.iter().map(|r| r.get(0)).collect()
        };
        for round in 0..24 {
            if round == 12 {
                c.batch_execute("begin; drop index tv").await.expect("drop");
            }
            if round == 18 {
                c.batch_execute("rollback").await.expect("rollback");
            }
            let q = v(&[
                (round * 37 % 1000) as f32,
                (round * 211 % 1000) as f32,
                500.0,
            ]);
            let text = format!("[{},{},{}]", q.0[0], q.0[1], q.0[2]);
            let (cat, limit) = (round % 3, 1 + i64::from(round % 4));
            let want = ids(c.query(&exact, &[&q, &cat, &limit]).await.expect("exact"));
            assert_eq!(want.len() as i64, limit);
            let found = c.query(&near, &[&q, &cat, &limit]).await.expect("search");
            assert!(found
                .windows(2)
                .all(|w| w[0].get::<_, f64>(1) <= w[1].get(1)));
            assert_eq!(ids(found), want, "round {round}");
            let found = c.query(&texts, &[&text, &cat, &limit]).await.expect("text");
            assert_eq!(ids(found), want, "round {round}, as text");
        }
        // A plan kept refuses what a first one does.
        for (params, state) in [
            ((v(&[1.0, 2.0]), 1, 5i64), "22000"),
            ((v(&[1.0, 2.0, 3.0]), 1, -5), "2201W"),
        ] {
            let (q, cat, limit) = params;
            let e = c
                .query(&near, &[&q, &cat, &limit])
                .await
                .expect_err("refused");
            assert_eq!(e.code().map(|c| c.code()), Some(state));
        }
    });
}

/// The distances of `t`'s rows nearest `q`, by the index and without it.
async fn nearest(c: &Client, q: &str) -> [Vec<String>; 2] {
    let column = async |sql: &str| -> Vec<String> {
        let messages = c.simple_query(sql).await.expect(sql);
        let rows = messages.iter().filter_map(|m| match m {
            SimpleQueryMessage::Row(r) => Some(r.get(0).expect("a value").to_string()),
            _ => None,
        });
        rows.collect()
    };
    let mut found = [Vec::new(), Vec::new()];
    for (i, order) in ["", " + 0"].iter().enumerate() {
        let sql = format!("select v <-> '{q}' from t order by (v <-> '{q}'){order} limit 20");
        let plan = column(&format!("explain {sql}")).await.join("\n");
        assert_eq!(plan.contains("Index Scan using tv"), i == 0, "{plan}");
        found[i] = column(&sql).await;
    }
    found
}

/// `t`'s rows by their distance from a vector, once with the index if it
/// may be read and once without. Answers whether it was read.
async fn agrees(c: &Client, what: &str, ix: &Index) -> bool {
    let Index { order, filter, .. } = ix;
    let sql = format!("select id, {order} from t where {filter} order by {order} limit 1000");
    let mut answers = Vec::new();
    let mut read = false;
    for on in ["on", "off"] {
        let sets = ["enable_indexscan", "enable_sort"].map(|s| match (s, on) {
            ("enable_sort", "on") => format!("set {s} = off"),
            _ => format!("set {s} = {on}"),
        });
        c.batch_execute(&format!("set hnsw.ef_search = 1000; {}", sets.join("; ")))
            .await
            .expect("set");
        let mut rows = Vec::new();
        for sql in [format!("explain {sql}"), sql.clone()] {
            for m in c.simple_query(&sql).await.expect(&sql) {
                let SimpleQueryMessage::Row(r) = m else {
                    continue;
                };
                if r.len() == 1 {
                    read |= on == "on" && r.get(0).is_some_and(|l| l.contains("Order By"));
                } else {
                    rows.push((r.get(1).map(str::to_string), r.get(0).map(str::to_string)));
                }
            }
        }
        rows.sort();
        answers.push(rows);
    }
    c.batch_execute("reset enable_indexscan; reset enable_sort")
        .await
        .expect("reset");
    assert!(!answers[1].is_empty(), "{what}");
    assert_eq!(answers[0], answers[1], "{what}");
    read
}

struct Index {
    made: &'static str,
    order: &'static str,
    filter: &'static str,
}

const PLAIN: Index = Index {
    made: "create index tv on t using hnsw (v vector_l2_ops)",
    order: "v <-> '[1,2]'",
    filter: "true",
};

/// A table made anew, `ix` over it, and `c`'s transaction, whose snapshot
/// `other` has then committed changes since.
async fn behind(c: &Client, other: &Client, ix: Option<&Index>) {
    c.batch_execute(&format!(
        "drop table if exists t; \
         create table t (id int primary key, k int, v vector(2)); \
         insert into t select i, i % 3, array[i * 7 % 31, i * 13 % 37]::vector \
         from generate_series(1, 60) i; {}",
        ix.map_or("", |ix| ix.made)
    ))
    .await
    .expect("a table");
    c.batch_execute("begin isolation level repeatable read; select count(*) from t")
        .await
        .expect("a snapshot");
    other
        .batch_execute(
            "insert into t select i, i % 3, array[i * 7 % 31, i * 13 % 37]::vector \
             from generate_series(61, 90) i; \
             update t set v = v + '[0.5,0.25]' where id between 1 and 9; \
             delete from t where id between 20 and 25",
        )
        .await
        .expect("changes");
}

/// PostgreSQL builds an index over every row the table holds, those the
/// transaction's snapshot does not see among them, and that transaction
/// reads it no more than it sees them (`indcheckxmin`).
#[test]
fn an_index_built_under_an_older_snapshot_holds_every_row() {
    let server = PgServer::builder().start().expect("start");
    Runtime::new().expect("runtime").block_on(async {
        let (c, other) = (connect(&server.dsn()).await, connect(&server.dsn()).await);
        c.batch_execute("create extension vector")
            .await
            .expect("vector");
        for ix in [
            PLAIN,
            Index {
                made: "create index tv on t using hnsw (v vector_l2_ops) where k = 1",
                filter: "k = 1",
                ..PLAIN
            },
            Index {
                made: "create index tv on t using hnsw (((v + v)::vector(2)) vector_l2_ops)",
                order: "(v + v)::vector(2) <-> '[1,2]'",
                ..PLAIN
            },
        ] {
            let what = ix.made;
            behind(&c, &other, None).await;
            c.batch_execute(what).await.expect(what);
            assert!(!agrees(&c, what, &ix).await, "{what}");
            c.batch_execute("update t set v = '[9,9]' where id = 40; commit")
                .await
                .expect("commit");
            for c in [&c, &other] {
                assert!(agrees(c, what, &ix).await, "{what}");
            }
            for sql in [
                "update t set v = v + '[0.125,0]' where id % 2 = 0",
                "vacuum t",
            ] {
                other.batch_execute(sql).await.expect(sql);
            }
            assert!(agrees(&c, what, &ix).await, "{what}");
            for again in ["reindex table t", "reindex index tv"] {
                behind(&c, &other, Some(&ix)).await;
                c.batch_execute(again).await.expect(again);
                agrees(&c, again, &ix).await;
                c.batch_execute("commit").await.expect("commit");
                assert!(agrees(&other, again, &ix).await, "{again}: {what}");
            }
        }
    });
}

/// Whatever gives a table or its index new storage leaves an index that
/// answers as the table does: by itself, rolled back to a savepoint, and
/// under a snapshot older than the table's rows.
#[test]
fn an_index_answers_as_its_table_after_every_rewrite() {
    let server = PgServer::builder().start().expect("start");
    Runtime::new().expect("runtime").block_on(async {
        let (c, other) = (connect(&server.dsn()).await, connect(&server.dsn()).await);
        c.batch_execute("create extension vector")
            .await
            .expect("vector");
        let fill = "insert into t (id, v) select i, array[i, i]::vector \
                    from generate_series(300, 320) i";
        for ddl in [
            "reindex table t",
            "reindex index tv",
            "vacuum full t",
            "cluster t using t_pkey",
            "truncate t",
            "alter table t add column z int default 3",
            "alter table t add column r float8 default random()",
            "alter table t alter column id type bigint",
            "alter table t alter column v type vector(2) using v + '[1,1]'",
            "alter table t drop column k",
            "alter table t set unlogged",
            "alter table t drop constraint t_pkey",
        ] {
            behind(&c, &other, Some(&PLAIN)).await;
            c.batch_execute("commit").await.expect("commit");
            c.batch_execute(ddl).await.expect(ddl);
            other.batch_execute(fill).await.expect(fill);
            assert!(agrees(&other, ddl, &PLAIN).await, "{ddl}");
            for sql in ["update t set v = '[1,3]' where id = 310", "vacuum t"] {
                other.batch_execute(sql).await.expect(sql);
            }
            assert!(agrees(&c, ddl, &PLAIN).await, "{ddl}");
            if ddl.starts_with("vacuum") {
                continue;
            }
            behind(&c, &other, Some(&PLAIN)).await;
            c.batch_execute("commit; begin; savepoint s")
                .await
                .expect("a block");
            c.batch_execute(ddl).await.expect(ddl);
            c.batch_execute(fill).await.expect(fill);
            assert!(agrees(&c, ddl, &PLAIN).await, "{ddl} in a block");
            c.batch_execute("rollback to s").await.expect("rollback");
            assert!(agrees(&c, ddl, &PLAIN).await, "{ddl} rolled back");
            c.batch_execute("commit").await.expect("commit");
            assert!(agrees(&other, ddl, &PLAIN).await, "{ddl} then");
            behind(&c, &other, Some(&PLAIN)).await;
            // Some cannot, for the rows changed since.
            if c.batch_execute(ddl).await.is_ok() {
                c.batch_execute(fill).await.expect(fill);
                agrees(&c, ddl, &PLAIN).await;
                c.batch_execute("commit").await.expect("commit");
            } else {
                c.batch_execute("rollback").await.expect("rollback");
            }
            for c in [&other, &c] {
                assert!(agrees(c, ddl, &PLAIN).await, "{ddl} behind");
            }
        }
    });
}

/// A process killed with SIGKILL while rows come and go: the index opened
/// again finds what the table holds. The entries of a transaction the kill
/// cut off stay until VACUUM and take `hnsw.ef_search` places, as after a
/// rollback in pgvector, so the searches here have places to spare.
#[test]
fn an_index_agrees_with_its_table_after_a_kill() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    const CHILD: &str = "SECANTUS_PG_VECTOR_KILL_CHILD";
    let start = |store: &std::path::Path| {
        PgServer::builder()
            .storage_path(store)
            .preallocate_log(false)
            .start()
            .expect("start")
    };
    if let Ok(store) = std::env::var(CHILD) {
        let server = start(store.as_ref());
        println!("\nserving {}", server.dsn());
        loop {
            std::thread::park();
        }
    }
    let rt = Runtime::new().expect("runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    for round in 0..3 {
        let mut child = Command::new(std::env::current_exe().expect("this test"))
            .args([
                "--exact",
                "an_index_agrees_with_its_table_after_a_kill",
                "--nocapture",
            ])
            .env(CHILD, dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .expect("a child");
        let dsn = std::io::BufReader::new(child.stdout.take().expect("its output"))
            .lines()
            .find_map(|l| {
                l.expect("a line")
                    .strip_prefix("serving ")
                    .map(str::to_string)
            })
            .expect("the child serves");
        rt.block_on(async {
            let c = connect(&dsn).await;
            if round == 0 {
                c.batch_execute(
                    "create extension vector; create table t (id int primary key, v vector(2)); \
                     create index tv on t using hnsw (v vector_l2_ops)",
                )
                .await
                .expect("create");
            }
            c.batch_execute("set enable_seqscan = off; set hnsw.ef_search = 1000")
                .await
                .expect("set");
            for q in ["[7,9]", "[500,500]"] {
                let [found, exact] = nearest(&c, q).await;
                assert_eq!(found, exact, "round {round}");
                assert_eq!(found.len(), if round == 0 { 0 } else { 20 });
            }
            c.batch_execute(&format!(
                "insert into t select {round}000 + i, \
                     array[i * 7919 % 1013 + {round} * 0.25, i * 104729 % 1031]::vector \
                 from generate_series(1, 400) i; \
                 delete from t where id % 7 = {round}; \
                 update t set v = v + '[0.125,3]' where id % 5 = {round}"
            ))
            .await
            .expect("changes");
            c.batch_execute(
                "begin; \
                 insert into t values (-1, '[7,9]'); \
                 update t set v = v + '[0.5,0.5]' where id % 3 = 0; \
                 delete from t where id % 3 = 1",
            )
            .await
            .expect("changes left open");
            // SIGKILL: no destructor, no close, no flush.
            child.kill().expect("kill");
            child.wait().expect("wait");
        });
    }
    let server = start(dir.path());
    rt.block_on(async {
        let c = connect(&server.dsn()).await;
        c.batch_execute("set enable_seqscan = off; set hnsw.ef_search = 1000")
            .await
            .expect("set");
        for state in ["as opened", "vacuumed"] {
            for i in 0..40 {
                let q = format!("[{},{}]", i * 211 % 1013, i * 37 % 1031);
                let [found, exact] = nearest(&c, &q).await;
                assert_eq!(exact.len(), 20);
                assert_eq!(found, exact, "{q} {state}");
            }
            c.batch_execute("vacuum t").await.expect("vacuum");
        }
    });
}

/// `CREATE DATABASE ... TEMPLATE` gives the copy indexes of its own.
#[test]
fn a_database_made_from_a_template_has_its_indexes() {
    let server = PgServer::builder().start().expect("start");
    Runtime::new().expect("runtime").block_on(async {
        let dsn = |db: &str| format!("{} dbname={db}", server.dsn());
        connect(&server.dsn())
            .await
            .batch_execute("create database a")
            .await
            .expect("create a");
        connect(&dsn("a"))
            .await
            .batch_execute(
                "create extension vector; create table t (id int primary key, v vector(2)); \
                 insert into t select i, array[i, i]::vector from generate_series(1, 200) i; \
                 create index tv on t using hnsw (v vector_l2_ops)",
            )
            .await
            .expect("fill a");
        connect(&server.dsn())
            .await
            .batch_execute("create database b template a")
            .await
            .expect("create b");
        let (a, b) = (connect(&dsn("a")).await, connect(&dsn("b")).await);
        for c in [&a, &b] {
            c.batch_execute("set enable_seqscan = off")
                .await
                .expect("set");
        }
        b.batch_execute("insert into t values (1000, '[3.1,3.1]')")
            .await
            .expect("insert");
        for (c, is_there) in [(&a, false), (&b, true)] {
            let [found, exact] = nearest(c, "[3.1,3.1]").await;
            assert_eq!(found[0] == "0", is_there);
            assert_eq!(found, exact);
        }
    });
}
