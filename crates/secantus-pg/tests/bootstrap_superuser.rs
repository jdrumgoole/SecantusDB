//! A server whose bootstrap superuser has a name of its own, as a cluster
//! `initdb --username app` made: the catalogues list it, and it owns what
//! the sessions of that name make. Every answer is PostgreSQL 16's.

use tokio_postgres::NoTls;

#[test]
fn the_named_bootstrap_superuser_is_a_role_like_any_other() {
    assert!(secantus_pg::name_bootstrap_superuser("app"));
    assert!(!secantus_pg::name_bootstrap_superuser("other"));
    // It is who a process made ready ahead of need logs in as.
    secantus_pg::prepare().unwrap();
    let home = tempfile::tempdir().unwrap();
    let server = secantus_pg::PgServer::builder()
        .storage_path(home.path())
        .trust_unknown_users(true)
        .start()
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let dsn = format!(
            "host=127.0.0.1 port={} user=app dbname=postgres",
            server.port()
        );
        let (client, connection) = tokio_postgres::connect(&dsn, NoTls).await.unwrap();
        tokio::spawn(connection);
        client
            .batch_execute("create table t(a int); create schema s authorization app")
            .await
            .unwrap();
        for (sql, expected) in [
            (
                "select concat_ws('|', oid, rolname, rolsuper, rolcreatedb) from pg_roles
                 where rolname = current_user",
                "10|app|t|t",
            ),
            ("select usename::text from pg_user where usesuper", "app"),
            (
                "select r.rolname::text from pg_class c join pg_roles r on r.oid = c.relowner
                 where relname = 't'",
                "app",
            ),
            ("select 10::regrole::text", "app"),
            (
                "select pg_get_userbyid(datdba)::text from pg_database where datname = 'postgres'",
                "app",
            ),
            (
                "select string_agg(distinct pg_get_userbyid(nspowner), ',') from pg_namespace
                 where nspname in ('s', 'pg_catalog')",
                "app",
            ),
        ] {
            let found = client.query(sql, &[]).await.unwrap();
            let found: Vec<String> = found.iter().map(|r| r.get(0)).collect();
            assert_eq!(found, [expected], "{sql}");
        }
        let refused = client.batch_execute("drop role app").await.unwrap_err();
        assert_eq!(refused.code().unwrap().code(), "55006", "the current user");
        let refused = client
            .batch_execute("grant select on t to postgres")
            .await
            .unwrap_err();
        assert_eq!(refused.code().unwrap().code(), "42704", "no role postgres");
    });
}
