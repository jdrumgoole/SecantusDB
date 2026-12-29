//! A text longer than one allocation may be is refused before it is made
//! (`MaxAllocSize`), as PostgreSQL refuses it. Rust ends the process where an
//! allocation cannot be made, and every connection with it.

use std::sync::Arc;

use secantus_pg::{bind, DatabaseRegistry};
use secantus_storage::Storage;

#[test]
fn a_length_no_allocation_may_have_is_the_statements_error() {
    let home = tempfile::tempdir().unwrap();
    let storage = Storage::open(home.path().to_str().unwrap()).unwrap();
    let databases = Arc::new(DatabaseRegistry::new("postgres", Vec::new()));
    let server = bind("127.0.0.1:0", storage, databases).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        // Each as PostgreSQL 16.16 answers it.
        for sql in [
            "select repeat('x', 2147483647)",
            "select length(repeat('0123456789', 200000000))",
            "select lpad('x', 1000000000)",
            "select rpad('x', 268435456, 'ab')",
            "select repeat('x', i * 1000000000) from generate_series(1, 2) i",
        ] {
            let refused = client.query(sql, &[]).await.unwrap_err();
            let refused = refused.as_db_error().unwrap_or_else(|| panic!("{sql}"));
            assert_eq!(refused.code().code(), "54000", "{sql}");
            assert_eq!(refused.message(), "requested length too large", "{sql}");
        }
        for (sql, length) in [
            ("select length(repeat('', 2147483647))", 0),
            ("select length(repeat('x', -1))", 0),
            ("select length(lpad('x', 1000000000, ''))", 1),
            ("select length(repeat('ab', 3))", 6),
        ] {
            let row = client.query_one(sql, &[]).await.unwrap();
            assert_eq!(row.get::<_, i32>(0), length, "{sql}");
        }
    });
    server.stop().unwrap();
}
