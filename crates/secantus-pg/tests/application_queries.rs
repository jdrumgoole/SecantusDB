//! What the test suites of applications met that no driver's suite had
//! (langgraph-checkpoint-postgres, langchain-postgres, @keyv/postgres,
//! @feathersjs/knex, dbos). Every answer is PostgreSQL's, 16 or 15.20,
//! measured 2027-01-01.

use std::sync::Arc;

use secantus_pg::{bind, DatabaseRegistry, RunningPgServer};
use secantus_storage::Storage;
use tokio::runtime::Runtime;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

fn start(home: &std::path::Path) -> RunningPgServer {
    let storage = Storage::open(home.to_str().unwrap()).unwrap();
    let databases = Arc::new(DatabaseRegistry::new("postgres", Vec::new()));
    bind("127.0.0.1:0", storage, databases).unwrap()
}

async fn connect(dsn: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(dsn, NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

fn with_server(f: impl AsyncFnOnce(String)) {
    let home = tempfile::tempdir().unwrap();
    let mut server = start(home.path());
    Runtime::new().unwrap().block_on(f(server.dsn()));
    server.stop();
}

/// The rows as psql's `-At` prints them.
async fn rows(client: &Client, sql: &str) -> Vec<String> {
    let messages = client.simple_query(sql).await;
    let messages = messages.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let mut out = Vec::new();
    for m in messages {
        if let SimpleQueryMessage::Row(r) = m {
            let fields = (0..r.len()).map(|i| r.get(i).unwrap_or_default());
            out.push(fields.collect::<Vec<_>>().join("|"));
        }
    }
    out
}

/// A FROM function whose argument is the outer row's, with no table to its
/// name: joined to another item, named by its own name where it has no
/// alias, and inside a derived table.
#[test]
fn a_joined_from_function_reads_the_outer_row() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table cp(id int, c jsonb);
                 insert into cp values (1, '{\"v\": {\"a\": \"1\", \"b\": \"2\"}}');
                 create table bl(ch text, ver text, b text);
                 insert into bl values ('a', '1', 'x'), ('b', '2', 'y'), ('b', '3', 'z')",
            )
            .await
            .unwrap();
        for (sql, expected) in [
            (
                "select id, (select array_agg(bl.ch || bl.b) from jsonb_each_text(c->'v')
                 inner join bl on bl.ch = jsonb_each_text.key and bl.ver = jsonb_each_text.value)
                 from cp",
                "1|{ax,by}",
            ),
            (
                "select id, (select array_agg(bl.ch || bl.b) from jsonb_each_text(c->'v') e
                 inner join bl on bl.ch = e.key and bl.ver = e.value) from cp",
                "1|{ax,by}",
            ),
            (
                "select id, (select count(*) from bl inner join jsonb_each_text(c->'v') e
                 on bl.ch = e.key and bl.ver = e.value) from cp",
                "1|2",
            ),
            (
                "select id from cp where exists
                 (select 1 from jsonb_each_text(c->'v') e join bl on bl.ch = e.key)",
                "1",
            ),
            (
                "select id, (select string_agg(p, '.' order by i) from
                 (select p, row_number() over () as i
                  from unnest(regexp_split_to_array(dotted, '\\.')) as p limit 2) q)
                 from (select id, 'x.y.z'::text as dotted from cp) z",
                "1|x.y",
            ),
            // The nearer scope's column of the same name still wins.
            (
                "select id, (select count(*) from (select '{\"q\": 1}'::jsonb) s(c)
                 cross join jsonb_each_text(c) e) from cp",
                "1|1",
            ),
            (
                "select id, (select count(*) from generate_series(1, 3) id
                 join generate_series(1, id) h on true) from cp",
                "1|6",
            ),
        ] {
            assert_eq!(rows(&client, sql).await, [expected], "{sql}");
        }
        let missing = "select id, (select count(*) from jsonb_each_text(nosuch) e
                       join bl on true) from cp";
        let refused = client.simple_query(missing).await.unwrap_err();
        assert_eq!(refused.code().unwrap().code(), "42703");
    });
}

/// An untyped literal or parameter beside a `name` is read as one, so the
/// name an object was created with finds it whatever its length; one typed
/// `text` or `varchar` is compared whole.
#[test]
fn a_name_longer_than_a_name_finds_what_it_named() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        let long = "an_index_on_a_table_whose_name_is_longer_than_a_name_may_be_97374b131b13";
        client
            .batch_execute(&format!(
                "create table t(a int); create index \"{long}\" on t(a)"
            ))
            .await
            .unwrap();
        for (test, found) in [
            (format!("indexname = '{long}'"), "1"),
            (format!("'{long}' = indexname"), "1"),
            (format!("indexname in ('{long}')"), "1"),
            (format!("indexname = any('{{{long}}}')"), "1"),
            (format!("indexname <> '{long}'"), "0"),
            (format!("indexname = '{long}'::varchar"), "0"),
            (format!("indexname = '{long}'::text"), "0"),
        ] {
            let sql = format!("select count(*) from pg_indexes where tablename = 't' and {test}");
            assert_eq!(rows(&client, &sql).await, [found], "{sql}");
            let sql = sql
                .replace("pg_indexes", "pg_class")
                .replace("tablename = 't' and", "relname like 'an_index%' and");
            let sql = sql.replace("indexname", "relname");
            assert_eq!(rows(&client, &sql).await, [found], "{sql}");
        }
        for sql in [
            "select count(*) from pg_indexes where indexname = $1",
            "select count(*) from pg_class where relname = $1",
        ] {
            let count: i64 = client.query_one(sql, &[&Name(long)]).await.unwrap().get(0);
            assert_eq!(count, 1, "{sql}");
        }
    });
}

/// A parameter of a type left to the server, sent as text.
#[derive(Debug)]
struct Name(&'static str);

impl tokio_postgres::types::ToSql for Name {
    fn to_sql(
        &self,
        ty: &tokio_postgres::types::Type,
        out: &mut bytes::BytesMut,
    ) -> Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        assert_eq!(ty, &tokio_postgres::types::Type::NAME);
        out.extend_from_slice(self.0.as_bytes());
        Ok(tokio_postgres::types::IsNull::No)
    }

    fn accepts(_: &tokio_postgres::types::Type) -> bool {
        true
    }

    fn encode_format(&self, _: &tokio_postgres::types::Type) -> tokio_postgres::types::Format {
        tokio_postgres::types::Format::Text
    }

    tokio_postgres::types::to_sql_checked!();
}

/// Sessions that index one table at once each record its size; none meets
/// the other's record (`could not record the comment: E11000 duplicate key`).
#[test]
fn indexes_made_at_once_record_the_tables_size() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        for round in 0..6 {
            client
                .batch_execute(&format!(
                    "create table k{round}(a int, b int);
                     insert into k{round} select i, i from generate_series(1, 50) i"
                ))
                .await
                .unwrap();
            let sessions = (0..8).map(|n| {
                let dsn = dsn.clone();
                tokio::spawn(async move {
                    let client = connect(&dsn).await;
                    let sql = format!("create index k{round}_{n} on k{round}(a, b)");
                    client.batch_execute(&sql).await
                })
            });
            for session in sessions.collect::<Vec<_>>() {
                session.await.unwrap().unwrap();
            }
            let size = format!("select reltuples from pg_class where relname = 'k{round}'");
            assert_eq!(rows(&client, &size).await, ["50"]);
        }
    });
}

/// An error names the C file, line and function PostgreSQL raises it in.
#[test]
fn an_error_says_where_postgresql_raises_it() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute("create table u(id int primary key); insert into u values (1)")
            .await
            .unwrap();
        for (sql, file, routine) in [
            (
                "select * from u where id = '568225fbfe21222432e836ff'",
                "numutils.c",
                "pg_strtoint32",
            ),
            (
                "insert into u values (1)",
                "nbtinsert.c",
                "_bt_check_unique",
            ),
            (
                "select * from nosuch",
                "parse_relation.c",
                "parserOpenTable",
            ),
        ] {
            let refused = client.simple_query(sql).await.unwrap_err();
            let refused = refused.as_db_error().unwrap();
            assert_eq!(refused.file(), Some(file), "{sql}");
            assert_eq!(refused.routine(), Some(routine), "{sql}");
            assert!(refused.line().is_some_and(|l| l > 0), "{sql}");
        }
    });
}

/// A WITH item's subqueries read the items before it: a plain one, one that
/// writes, one of a WITH RECURSIVE, and the nearest of two of one name.
#[test]
fn a_with_item_reads_the_items_before_it_in_its_subqueries() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table wf(w text primary key, x text);
                 insert into wf values ('a', 'me');
                 create table st(w text, o int)",
            )
            .await
            .unwrap();
        for (sql, expected) in [
            (
                "with i as (insert into st values ('a', 1) returning 1),
                 l as (select x from wf where w = 'a' and exists (select 1 from i)
                       for no key update)
                 select (select x from l)",
                "me",
            ),
            // The table itself is read as it was before the statement.
            (
                "with i as (insert into st values ('a', 2) returning o),
                 l as (select x from wf where 2 in (select o from i))
                 select x, (select count(*) from st where o = 2) from l",
                "me|0",
            ),
            (
                "with i as (select 1 a), l as (select x, (select a from i) from wf)
                 select * from l",
                "me|1",
            ),
            (
                "with i as (select 1 a), l as (select x from wf where exists (select 1 from i)),
                 m as (select x from l where x in (select x from l) and exists (select 1 from i))
                 select (select x from m), (select count(*) from l)",
                "me|1",
            ),
            (
                "with recursive i(a) as (select 1 union all select a + 1 from i where a < 3),
                 l as (select x from wf where 3 in (select a from i)) select x from l",
                "me",
            ),
            (
                "with i as (select 1 a),
                 j as (with i as (select 2 a) select a from i where a in (select a from i))
                 select * from j",
                "2",
            ),
        ] {
            assert_eq!(rows(&client, sql).await, [expected], "{sql}");
        }
    });
}

/// `pg_notify` over a FROM list sends one notification a row, and answers
/// the empty text of a void function.
#[test]
fn pg_notify_sends_one_a_row() {
    with_server(async |dsn| {
        let (client, mut connection) = tokio_postgres::connect(&dsn, NoTls).await.unwrap();
        let (tx, mut notices) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(Ok(m)) = std::future::poll_fn(|cx| connection.poll_message(cx)).await {
                if let tokio_postgres::AsyncMessage::Notification(n) = m {
                    tx.send(format!("{}:{}", n.channel(), n.payload())).unwrap();
                }
            }
        });
        client.batch_execute("listen c").await.unwrap();
        assert_eq!(
            rows(
                &client,
                "select pg_notify('c', p), p from unnest(array['a', 'b']) p"
            )
            .await,
            ["|a", "|b"]
        );
        assert_eq!(
            rows(
                &client,
                "select count(pg_notify('c', p || '!')) from unnest(array['x', 'y']) p"
            )
            .await,
            ["2"]
        );
        for expected in ["c:a", "c:b", "c:x!", "c:y!"] {
            let n = tokio::time::timeout(std::time::Duration::from_secs(10), notices.recv()).await;
            assert_eq!(n.unwrap().unwrap(), expected);
        }
    });
}

/// A NOTIFY is its database's own: a listener on the same channel in another
/// one is not told (pgqueuer's tests share a channel name across theirs).
#[test]
fn a_notification_stays_in_its_database() {
    with_server(async |dsn| {
        let here = connect(&dsn).await;
        here.batch_execute("create database other_db")
            .await
            .unwrap();
        let other = dsn.replace("dbname=postgres", "dbname=other_db");
        assert_ne!(other, dsn);
        let (listener, mut connection) = tokio_postgres::connect(&other, NoTls).await.unwrap();
        let (tx, mut notices) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(Ok(m)) = std::future::poll_fn(|cx| connection.poll_message(cx)).await {
                if let tokio_postgres::AsyncMessage::Notification(n) = m {
                    tx.send(n.payload().to_string()).unwrap();
                }
            }
        });
        listener.batch_execute("listen c").await.unwrap();
        here.batch_execute("notify c, 'elsewhere'").await.unwrap();
        let there = connect(&other).await;
        there.batch_execute("notify c, 'here'").await.unwrap();
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), notices.recv()).await;
        assert_eq!(n.unwrap().unwrap(), "here");
    });
}

/// `string_agg` takes what has an implicit cast to text, computed or not.
#[test]
fn string_agg_over_a_computed_name_or_varchar() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        for (sql, expected) in [
            (
                "select string_agg(i::varchar, ',') from generate_series(1, 2) i",
                "1,2",
            ),
            (
                "select string_agg(relname::name, ',' order by relname) from pg_class
                 where relname in ('pg_class', 'pg_type')",
                "pg_class,pg_type",
            ),
            (
                "select string_agg(distinct pg_get_userbyid(10), ',') from generate_series(1, 2)",
                "postgres",
            ),
        ] {
            assert_eq!(rows(&client, sql).await, [expected], "{sql}");
        }
        let refused = client
            .simple_query("select string_agg(i + 1, ',') from generate_series(1, 2) i")
            .await
            .unwrap_err();
        let refused = refused.as_db_error().unwrap();
        assert_eq!(refused.code().code(), "42883");
        assert_eq!(
            refused.message(),
            "function string_agg(integer, unknown) does not exist"
        );
    });
}

/// `DROP DATABASE ... WITH (FORCE)` ends the sessions on the database, which
/// the plain form waits for and then refuses; only its owner may drop one.
#[test]
fn drop_database_with_force_ends_its_sessions() {
    with_server(async |dsn| {
        let admin = connect(&dsn).await;
        for sql in [
            "create role mine login",
            "create role other login",
            "create database app owner mine",
        ] {
            admin.batch_execute(sql).await.unwrap();
        }
        let config: tokio_postgres::Config = dsn.parse().unwrap();
        let on_app = async || {
            let (client, connection) = config.clone().dbname("app").connect(NoTls).await.unwrap();
            (client, tokio::spawn(connection))
        };
        let (idle, idle_connection) = on_app().await;
        idle.simple_query("select 1").await.unwrap();
        let (busy, busy_connection) = on_app().await;
        busy.batch_execute("begin; create table t(a int)")
            .await
            .unwrap();

        admin.batch_execute("set role other").await.unwrap();
        let refused = admin
            .batch_execute("drop database app with (force)")
            .await
            .unwrap_err();
        let refused = refused.as_db_error().unwrap();
        assert_eq!(refused.code().code(), "42501");
        assert_eq!(refused.message(), "must be owner of database app");
        // Its owner may not end a superuser's sessions.
        admin.batch_execute("set role mine").await.unwrap();
        let refused = admin
            .batch_execute("drop database app with (force)")
            .await
            .unwrap_err();
        let refused = refused.as_db_error().unwrap();
        assert_eq!(refused.code().code(), "42501");
        assert_eq!(
            refused.message(),
            "must be a superuser to terminate superuser process"
        );
        idle.simple_query("select 1").await.unwrap();

        admin.batch_execute("reset role").await.unwrap();
        admin
            .batch_execute("drop database app with (force)")
            .await
            .unwrap();
        for connection in [idle_connection, busy_connection] {
            let ended = connection.await.unwrap().unwrap_err();
            assert_eq!(ended.code().unwrap().code(), "57P01");
        }
        assert_eq!(
            rows(
                &admin,
                "select count(*) from pg_database where datname = 'app'"
            )
            .await,
            ["0"]
        );
    });
}

/// A PL/pgSQL variable is substituted for a column reference only, so a
/// parameter may share its name with a column written to, an alias, a WITH
/// item, a window or a type.
#[test]
fn a_plpgsql_parameter_shares_its_name_with_what_is_no_reference() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute("create table wu(id text primary key, name text, n int)")
            .await
            .unwrap();
        for (arguments, body, call, expected) in [
            (
                "wid text, name text",
                "begin insert into wu(id, name) values (wid, name)
                 on conflict (id) do update set name = excluded.name; return name; end",
                "'a', 'x'",
                "x",
            ),
            (
                "wid text, name text",
                "begin update wu set name = f.name where id = wid; return name; end",
                "'a', 'y'",
                "y",
            ),
            (
                "wid text, n int",
                "declare r record; begin select 5 as n, wid name into r;
                 return r.n || r.name; end",
                "'a', 1",
                "5a",
            ),
            (
                "x int",
                "declare r record; begin with x as (select 1 a), y(x) as (select 2)
                 select sum(x.a) s into r from x; return r.s; end",
                "1",
                "1",
            ),
            (
                "k int",
                "declare r record; begin for r in select * from (values (1, 2)) v(k, j)
                 loop return r.k; end loop; end",
                "1",
                "1",
            ),
            (
                "epoch int",
                "begin return extract(epoch from interval '5 seconds')::int + epoch; end",
                "4",
                "9",
            ),
            (
                "v int, text text",
                "begin return v::text || text; end",
                "4, 'q'",
                "4q",
            ),
            (
                "w int",
                "declare z text; begin select string_agg(u::text, ',' order by u) into z from
                 (select sum(x) over w as u from generate_series(1, 3) x window w as (order by x)) s;
                 return z || w; end",
                "4",
                "1,3,64",
            ),
        ] {
            client
                .batch_execute(&format!(
                    "drop function if exists f;
                     create function f({arguments}) returns text language plpgsql as $$ {body} $$"
                ))
                .await
                .unwrap();
            let call = format!("select f({call})");
            assert_eq!(rows(&client, &call).await, [expected], "{body}");
        }
        assert_eq!(rows(&client, "select id, name from wu").await, ["a|y"]);
        // The arbiter of ON CONFLICT is a column reference.
        client
            .batch_execute(
                "create function g(id text) returns text language plpgsql as
                 $$ begin insert into wu(id) values (1) on conflict (id) do nothing;
                 return id; end $$",
            )
            .await
            .unwrap();
        let refused = client.simple_query("select g('a')").await.unwrap_err();
        let refused = refused.as_db_error().unwrap();
        assert_eq!(refused.code().code(), "42702");
        assert_eq!(refused.message(), "column reference \"id\" is ambiguous");
    });
}

/// What a session waits for, in `pg_stat_activity`.
#[test]
fn a_session_shows_what_it_waits_for() {
    with_server(async |dsn| {
        let watcher = connect(&dsn).await;
        let sleeper = connect(&dsn).await;
        let pid = rows(&sleeper, "select pg_backend_pid()").await.remove(0);
        let waits = format!(
            "select state, wait_event_type, wait_event from pg_stat_activity where pid = {pid}"
        );
        assert_eq!(rows(&watcher, &waits).await, ["idle|Client|ClientRead"]);
        let sleep = tokio::spawn(async move {
            sleeper.simple_query("select pg_sleep(3)").await.unwrap();
            sleeper
        });
        let mut seen = Vec::new();
        for _ in 0..50 {
            seen = rows(&watcher, &waits).await;
            if seen == ["active|Timeout|PgSleep"] {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(seen, ["active|Timeout|PgSleep"]);
        drop(sleep.await.unwrap());
    });
}

/// A set operation whose first side aggregates, in the extended protocol,
/// where it is described before it runs.
#[test]
fn a_union_of_aggregates_is_described() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table ws(q text, pk varchar(5), st text, c bigint);
                 insert into ws values ('q', 'a', 'E', 1), ('q', 'a', 'P', 5), ('q', 'b', 'E', 3)",
            )
            .await
            .unwrap();
        let found = client
            .query(
                "select q, pk, max(c) from ws where st = $1 group by q, pk
                 union all select q, pk, max(c) from ws where st = $2 group by q, pk order by 3",
                &[&"E", &"P"],
            )
            .await
            .unwrap();
        let found: Vec<(String, String, i64)> = found
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect();
        let row = |pk: &str, c| ("q".to_string(), pk.to_string(), c);
        // `order by 3`, and by name below: the first side's columns.
        assert_eq!(found, [row("a", 1), row("b", 3), row("a", 5)]);
        for (sql, expected) in [
            (
                "select count(*) n from ws where st = $1 union all select count(*) from ws
                 order by n desc",
                vec![3i64, 2],
            ),
            (
                "select count(*) filter (where c > 1) from ws where st = $1
                 union all (select count(*) from ws union all select 7)",
                vec![1, 3, 7],
            ),
            (
                "select g.n from (select count(*) n from ws where st = $1
                 union select max(c) from ws) g order by 1",
                vec![2, 5],
            ),
        ] {
            let found = client.query(sql, &[&"E"]).await.unwrap();
            let found: Vec<i64> = found.iter().map(|r| r.get(0)).collect();
            assert_eq!(found, expected, "{sql}");
        }
    });
}

/// A WITH RECURSIVE inside an expression, run for each outer row where a
/// term of it reads one: asyncpg asks for every type it does not know with
/// one under a CASE, which pgqueuer's first statement needs.
#[test]
fn a_recursive_query_in_an_expression_reads_the_outer_row() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table rt(id int, parent int);
                 insert into rt values (1, null), (2, 1), (3, 2), (4, null), (5, 4);
                 create domain d1 as int; create domain d2 as d1",
            )
            .await
            .unwrap();
        let root = "with recursive a(n, d) as (
                 select r.parent, 0 from rt r where r.id = rt.id
                 union all
                 select r.parent, a.d + 1 from rt r, a where a.n = r.id and r.parent is not null
             ) select n from a order by d desc limit 1";
        for (sql, expected) in [
            (
                "select (with recursive a(n) as (select 1 union all select n + 1 from a where n < 3)
                 select max(n) from a)"
                    .to_string(),
                vec!["3"],
            ),
            (
                "select g, (with recursive a(n) as (select g union all select n + 1 from a
                 where n < 3) select max(n) from a) from generate_series(1, 4) g"
                    .to_string(),
                vec!["1|3", "2|3", "3|3", "4|4"],
            ),
            (
                format!("select id, ({root}) from rt order by 1"),
                vec!["1|", "2|1", "3|1", "4|", "5|4"],
            ),
            (
                format!("select id, case when id > 2 then ({root}) end from rt order by 1"),
                vec!["1|", "2|", "3|1", "4|", "5|4"],
            ),
            (
                "select id from rt where exists (with recursive a(n) as (select rt.parent
                 union all select r.parent from rt r join a on a.n = r.id)
                 select 1 from a where n = 1) order by 1"
                    .to_string(),
                vec!["2", "3"],
            ),
            // A working table read anew at each step, past the few first
            // scans of a statement.
            (
                "select id, (with recursive a(n, d) as (select rt.parent, 0 union
                 select r.parent, a.d + 1 from a, rt r where a.n = r.id and r.id > 0)
                 select string_agg(concat(n, ':', d), ' ' order by d) from a) from rt order by 1"
                    .to_string(),
                vec!["1|:0", "2|1:0 :1", "3|2:0 1:1 :2", "4|:0", "5|4:0 :1"],
            ),
            (
                "select typname, (with recursive b(oid, depth) as (
                     select t2.typbasetype, 0 from pg_type t2 where t2.oid = t.oid
                     union all
                     select t2.typbasetype, b.depth + 1 from pg_type t2, b
                     where b.oid = t2.oid and t2.typbasetype != 0
                 ) select oid from b order by depth desc limit 1)::regtype
                 from pg_type t where typname in ('d1', 'd2') order by 1"
                    .to_string(),
                vec!["d1|integer", "d2|integer"],
            ),
        ] {
            assert_eq!(rows(&client, &sql).await, expected, "{sql}");
        }
    });
}

/// Two values of an OR, one the start of the other, on an indexed column:
/// LangGraph's store asks for a namespace or anything below it
/// (`prefix = 'foo' or prefix like 'foo.%'`), and lost everything below.
#[test]
fn an_or_of_a_string_and_the_strings_it_starts_reads_both() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table sx(p text, v int);
                 insert into sx values ('foo', 1), ('foo.a', 2), ('foo.a.b', 3), ('foob', 4);
                 create index on sx(p)",
            )
            .await
            .unwrap();
        for (sql, expected) in [
            (
                "select p from sx where p = 'foo' or p like 'foo.%' order by v",
                vec!["foo", "foo.a", "foo.a.b"],
            ),
            (
                "select p from sx where p = 'foob' or p = 'foo' order by v",
                vec!["foo", "foob"],
            ),
            (
                "select p from sx where (p = 'foo' or p >= 'foo.a.b') and v > 0 order by p desc",
                vec!["foob", "foo.a.b", "foo"],
            ),
        ] {
            assert_eq!(rows(&client, sql).await, expected, "{sql}");
        }
    });
}

/// Django groups by a table's key as `GROUP BY 1`, and names its other
/// columns.
#[test]
fn a_key_grouped_by_position_or_by_name_fixes_its_tables_columns() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table g(id int primary key, a int, c text);
                 create table gc(id int primary key, g int references g, v int);
                 insert into g values (1, 1, 'x'), (2, 3, 'y');
                 insert into gc values (1, 1, 1), (2, 1, 5), (3, 2, 3)",
            )
            .await
            .unwrap();
        for (sql, expected) in [
            (
                "select g.id, g.a, g.c, min(gc.v) from g left join gc on g.id = gc.g
                 group by 1 order by 1",
                vec!["1|1|x|1", "2|3|y|3"],
            ),
            (
                "select g.id as x, c, case when a = min(gc.v) then 'min' end
                 from g join gc on gc.g = g.id group by x having a < 9 order by g.id",
                vec!["1|x|min", "2|y|min"],
            ),
            (
                "select g.id, a, sum(case when gc.id in (select x.id from gc x where x.v > 2)
                 then v else 0 end) from g join gc on gc.g = g.id group by 1 order by 1",
                vec!["1|1|5", "2|3|3"],
            ),
            (
                "select id, a, (select count(*) from gc where gc.g = g.id) from g group by g.id
                 having count(*) = (select 1) order by 1",
                vec!["1|1|2", "2|3|1"],
            ),
        ] {
            assert_eq!(rows(&client, sql).await, expected, "{sql}");
        }
        // Not the key: the other columns are not fixed.
        let refused = client
            .simple_query("select a, c, count(*) from g group by 1")
            .await
            .unwrap_err();
        assert_eq!(refused.code().unwrap().code(), "42803");
    });
}

/// A local time beside a `timestamptz` is an instant of the session's zone:
/// compared as UTC's, Django's lookups by date found nothing.
#[test]
fn a_timestamp_beside_a_timestamptz_is_of_the_sessions_zone() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "set time zone 'America/Chicago';
                 create table a(t timestamptz, l timestamp, d date);
                 insert into a values ('2005-07-27 00:00:00', '2005-07-27', '2005-07-27')",
            )
            .await
            .unwrap();
        for (sql, expected) in [
            (
                "select t = l, l = t, t = d, d = t, t <> l, t < l, t > l, t >= l, t <= l from a",
                vec!["t|t|t|t|f|f|f|t|t"],
            ),
            (
                "select t between l and l, t in (l), t is distinct from l, t = any(array[l]) from a",
                vec!["t|t|f|t"],
            ),
            (
                "select count(*) from a where t = '2005-07-27 00:00:00'::timestamp",
                vec!["1"],
            ),
            (
                "select count(*) from a where t >= '2005-07-27'::date and t <= l",
                vec!["1"],
            ),
            (
                "select greatest(t, l) = t, coalesce(l, t) = t, case when true then l else t end = t
                 from a",
                vec!["t|t|t"],
            ),
            (
                "select count(*) from a where (1, t) = (1, '2005-07-27'::timestamp)",
                vec!["1"],
            ),
            (
                "select (t, 1) = (l, 1), (d, 1) = (t, 1), (t, 1) in ((l, 2), (d, 1)), (1, t) < (1, l)
                 from a",
                vec!["t|t|t|f"],
            ),
            (
                "select count(*) from a x join a y on x.t = y.l",
                vec!["1"],
            ),
            (
                "select count(*) from a where exists (select 1 from a b where b.l = a.t)",
                vec!["1"],
            ),
            (
                "select '2005-07-27 05:00:00+00'::timestamptz = '2005-07-27'::timestamp",
                vec!["t"],
            ),
        ] {
            assert_eq!(rows(&client, sql).await, expected, "{sql}");
        }
        // 2005-07-27 00:00:00, as a timestamp parameter carries it.
        let day = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_122_422_400);
        let n: i64 = client
            .query_one("select count(*) from a where t = $1::timestamp", &[&day])
            .await
            .unwrap()
            .get(0);
        assert_eq!(n, 1);
    });
}

/// An aggregate over a grouped or DISTINCT subquery over a join reads its
/// groups, not the joined rows (Django's `.count()` of an annotated query).
#[test]
fn an_aggregate_over_a_grouped_join_reads_the_groups() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table a(id int primary key, n int);
                 create table b(id int primary key, aid int);
                 insert into a values (1, 10), (2, 20), (3, 30);
                 insert into b values (1, 1), (2, 1), (3, 2)",
            )
            .await
            .unwrap();
        for (sql, expected) in [
            (
                "select count(*) from
                 (select a.id from a left join b on a.id = b.aid group by a.id) s",
                "3",
            ),
            (
                "select count(*) from
                 (select a.id as c from a left join b on a.id = b.aid group by 1) s",
                "3",
            ),
            (
                "select max(n), sum(n) from
                 (select a.n from a join b on a.id = b.aid group by a.n) s",
                "20|30",
            ),
            (
                "select count(id) from
                 (select a.id, max(b.id) m from a left join b on a.id = b.aid group by a.id) s",
                "3",
            ),
            (
                "select count(*) from
                 (select distinct a.id from a left join b on a.id = b.aid) s",
                "3",
            ),
            (
                "select count(*) from
                 (select a.id from a left join b on a.id = b.aid group by a.id
                  having count(*) > 1) s",
                "1",
            ),
            (
                "select count(*) from
                 (select a.id from a left join b on a.id = b.aid group by a.id
                  having a.id > 1) s",
                "2",
            ),
            (
                "with s as (select a.id from a left join b on a.id = b.aid group by a.id)
                 select count(*) from s",
                "3",
            ),
            (
                "select count(*) from
                 (select a.id from a left join b on a.id = b.aid) s",
                "4",
            ),
        ] {
            assert_eq!(rows(&client, sql).await, [expected], "{sql}");
        }
    });
}

/// A column compared with a function of a column: the function's argument
/// is the column's type, not `text`.
#[test]
fn a_column_is_compared_with_a_function_of_a_column() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table b(id int primary key, r float8, t timestamp, n int);
                 insert into b values (1, 1.5, '2024-01-01', 5), (2, 1, '2024-02-02', -5)",
            )
            .await
            .unwrap();
        for (sql, expected) in [
            ("select id from b where t = date_trunc('year', t)", "1"),
            ("select id from b where t <> date_trunc('year', t)", "2"),
            ("select id from b where n = abs(n)", "1"),
            ("select id from b where r = sqrt(r)", "2"),
            (
                "select id from b where id = 1 group by id having sum(r) = sum(r)",
                "1",
            ),
            (
                "select id from b group by id having sum(r) < sum(n) order by id",
                "1",
            ),
        ] {
            assert_eq!(rows(&client, sql).await, [expected], "{sql}");
        }
        let error = client
            .batch_execute("select id from b where n = upper(n)")
            .await
            .unwrap_err();
        assert_eq!(error.code().unwrap().code(), "42883");
    });
}

/// A trigger that compares OLD with NEW whole runs for the operations that
/// leave one of them unassigned (pgqueuer's notifications).
#[test]
fn a_triggers_unassigned_record_is_null_as_a_whole() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table q(id int primary key, a int);
                 create table seen(n serial, what text);
                 create function f() returns trigger language plpgsql as $$ begin
                 if tg_op = 'UPDATE' and old is distinct from new then
                     insert into seen(what) values ('changed');
                 else
                     insert into seen(what) values
                     (concat_ws(' ', tg_op, old is null, new is null));
                 end if;
                 return null; end $$;
                 create trigger r after insert or update or delete on q
                 for each row execute function f();
                 insert into q values (1, 1);
                 update q set a = 2;
                 update q set a = 2;
                 delete from q;
                 drop trigger r on q;
                 create trigger s after insert or update or delete on q
                 for each statement execute function f();
                 insert into q values (1, 1);
                 update q set a = 2;
                 delete from q",
            )
            .await
            .unwrap();
        assert_eq!(
            rows(&client, "select what from seen order by n").await,
            [
                "INSERT t f",
                "changed",
                "UPDATE f f",
                "DELETE f t",
                "INSERT t t",
                "UPDATE t t",
                "DELETE t t",
            ]
        );
    });
}

/// A parameter of no type is the pid's `integer`, its timeout left out
/// (pg8000, which DBOS uses, declares no type for a number).
#[test]
fn an_untyped_parameter_is_a_pid_to_terminate() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        for sql in [
            "select pg_terminate_backend($1)",
            "select pg_cancel_backend($1)",
        ] {
            let statement = client.prepare(sql).await.unwrap();
            assert_eq!(
                statement.params(),
                [tokio_postgres::types::Type::INT4],
                "{sql}"
            );
            let sent: bool = client
                .query_one(&statement, &[&99_999_999_i32])
                .await
                .unwrap()
                .get(0);
            assert!(!sent, "{sql}");
        }
    });
}

/// `ORDER BY v->'k'` sorts as jsonb does, not by the value's text.
#[test]
fn a_jsonb_expression_sorts_as_jsonb() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                r#"create table jq(id int, v jsonb);
                 insert into jq values (1, '{"o":9}'), (2, '{"o":-10}'), (3, '{"o":10}'),
                 (4, '{"o":-2}')"#,
            )
            .await
            .unwrap();
        for (sql, expected) in [
            (
                "select id from jq order by v->'o'",
                vec!["2", "4", "1", "3"],
            ),
            (
                "select id, row_number() over (order by v->'o') from jq order by id",
                vec!["1|3", "2|1", "3|4", "4|2"],
            ),
            (
                "select string_agg(id::text, ',' order by v->'o') from jq",
                vec!["2,4,1,3"],
            ),
            (
                "select v->'o', count(*) from jq group by v->'o' order by v->'o' desc",
                vec!["10|1", "9|1", "-2|1", "-10|1"],
            ),
        ] {
            assert_eq!(rows(&client, sql).await, expected, "{sql}");
        }
    });
}

/// What Django reads a table's indexes with, and what it changes a key with.
#[test]
fn a_migrations_introspection_and_identity_changes() {
    with_server(async |dsn| {
        let client = connect(&dsn).await;
        client
            .batch_execute(
                "create table pk1(id int generated by default as identity primary key, a int, b int);
                 create index pk1d on pk1(b desc, a);
                 insert into pk1(a) values (1)",
            )
            .await
            .unwrap();
        assert_eq!(
            rows(
                &client,
                "select k.key, k.opt, k.n from pg_index i,
                 unnest(i.indkey, i.indoption) with ordinality k(key, opt, n)
                 where i.indexrelid = 'pk1d'::regclass order by n",
            )
            .await,
            ["3|3|1", "2|0|2"]
        );
        // A foreign key added with its column, checked at once for the
        // statements that follow (Django's `AddField`).
        client
            .batch_execute(
                "begin;
                 alter table pk1 add column up_id int null constraint pk1_up references pk1(id)
                 deferrable initially deferred;
                 set constraints pk1_up immediate;
                 commit",
            )
            .await
            .unwrap();
        assert_eq!(
            rows(
                &client,
                "select condeferrable, condeferred from pg_constraint where conname = 'pk1_up'",
            )
            .await,
            ["t|t"]
        );
        let error = async |sql: &str| {
            let e = client.simple_query(sql).await.unwrap_err();
            let e = e.as_db_error().unwrap();
            format!("{} {}", e.code().code(), e.message())
        };
        client
            .simple_query("alter table pk1 alter column id set generated always")
            .await
            .unwrap();
        assert!(error("insert into pk1(id) values (7)")
            .await
            .starts_with("428C9"));
        client
            .simple_query("alter table pk1 alter column id drop identity")
            .await
            .unwrap();
        assert_eq!(
            rows(
                &client,
                "select attidentity = '', attnotnull, to_regclass('pk1_id_seq') is null
                 from pg_attribute where attrelid = 'pk1'::regclass and attname = 'id'",
            )
            .await,
            ["t|t|t"]
        );
        assert_eq!(
            error("alter table pk1 alter column id drop identity").await,
            "55000 column \"id\" of relation \"pk1\" is not an identity column"
        );
        client
            .simple_query("alter table pk1 alter column id drop identity if exists")
            .await
            .unwrap();
        client
            .simple_query("alter table pk1 alter id add generated by default as identity")
            .await
            .unwrap();
    });
}
