//! What the statistics views count of a statement that finds its row by key
//! and tests another condition too: an index scan of one row. The other
//! condition once made it a sequential scan, and the whole table was read to
//! say of how many rows. The numbers are PostgreSQL 16's.

use secantus_pg::PgServer;
use tokio_postgres::{Client, NoTls};

async fn counted(client: &Client) -> [i64; 4] {
    client
        .batch_execute("select pg_stat_force_next_flush()")
        .await
        .expect("flush");
    let row = client
        .query_one(
            "select seq_scan, seq_tup_read, idx_scan, idx_tup_fetch
               from pg_stat_user_tables where relname = 't'",
            &[],
        )
        .await
        .expect("statistics");
    [row.get(0), row.get(1), row.get(2), row.get(3)]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_with_a_further_condition_is_an_index_scan() {
    let server = PgServer::start().expect("start");
    let (client, connection) = tokio_postgres::connect(&server.dsn(), NoTls)
        .await
        .expect("connect");
    tokio::spawn(connection);
    client
        .batch_execute(
            "create table t (id int primary key, n int);
             insert into t select i, i from generate_series(1, 2000) i;",
        )
        .await
        .expect("table");
    let mut before = counted(&client).await;
    for (sql, expected) in [
        ("update t set n = n + 1 where id = 7", [0, 0, 1, 1]),
        ("update t set n = 3 where id = 7 and n <> 2", [0, 0, 1, 1]),
        ("select * from t where id = 7 and n <> 2", [0, 0, 1, 1]),
        ("delete from t where id = 9 and n > 0", [0, 0, 1, 1]),
        ("update t set n = 1 where n = -5", [1, 1999, 0, 0]),
    ] {
        client.batch_execute(sql).await.expect(sql);
        let now = counted(&client).await;
        let took: [i64; 4] = std::array::from_fn(|i| now[i] - before[i]);
        assert_eq!(took, expected, "{sql}");
        before = now;
    }
}
