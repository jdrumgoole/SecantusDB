//! DDL and the catalog reads beside it, from two sessions: what each sees
//! of the other's indexes, types and tables, inside an open block, after a
//! savepoint rolls back, and once the block ends. The answers are
//! PostgreSQL 15.20's.
//!
//! A block's statements listed every table's indexes, every type and every
//! relation again, and a drop every dependent, so that each cost more the
//! more tables there were. They now read what they name, from lists kept
//! while nothing has changed them; a list kept too long, or read past the
//! block's own changes, answers a step here wrongly.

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

/// What PostgreSQL answers: the rows as text, NULL as `~`; a command with
/// none; the SQLSTATE and the message.
#[derive(Debug, PartialEq)]
enum Answer<'a> {
    Rows(Vec<String>),
    Done,
    Error(&'a str, &'a str),
}

enum Expected {
    Rows(&'static [&'static str]),
    Done,
    Error(&'static str, &'static str),
}
use Expected::{Done, Error, Rows};

/// Who runs each statement (an error inside a block rolls back to a
/// savepoint taken before it), the statement, and its answer.
const STEPS: &[(char, &str, Expected)] = &[
    ('a', "create table base (id int primary key, v int)", Done),
    ('a', "create index base_v on base (v)", Done),
    ('a', "insert into base values (1, 1), (2, 2)", Done),
    ('a', "begin", Done),
    ('a', "create table n1 (id int primary key, a int unique, b text)", Done),
    ('a', "create index n1_b on n1 (b)", Done),
    ('a', "select relname, relkind from pg_class where relname like 'n1%' order by 1", Rows(&["n1 | r", "n1_a_key | i", "n1_b | i", "n1_pkey | i"])),
    ('a', "select 'n1_b'::regclass, 'n1_pkey'::regclass, 'base_v'::regclass", Rows(&["n1_b | n1_pkey | base_v"])),
    ('a', "select * from n1_b", Error("42809", r#""n1_b" is an index"#)),
    ('a', "rollback", Done),
    ('a', "select to_regclass('n1_b'), to_regclass('n1'), to_regclass('base_v')", Rows(&["~ | ~ | base_v"])),
    ('a', "begin", Done),
    ('a', "create table n2 (id int constraint n2_key_named primary key, a int)", Done),
    ('a', "create index n2_a on n2 (a)", Done),
    ('a', "savepoint s1", Done),
    ('a', "create index n2_a2 on n2 (a)", Done),
    ('a', "create table n3 (x int unique)", Done),
    ('a', "select indexname, tablename from pg_indexes where schemaname = 'public' order by 1", Rows(&["base_pkey | base", "base_v | base", "n2_a | n2", "n2_a2 | n2", "n2_key_named | n2", "n3_x_key | n3"])),
    ('a', "create index n2_a2 on n2 (a)", Error("42P07", r#"relation "n2_a2" already exists"#)),
    ('a', "rollback to s1", Done),
    ('a', "select indexname, tablename from pg_indexes where schemaname = 'public' order by 1", Rows(&["base_pkey | base", "base_v | base", "n2_a | n2", "n2_key_named | n2"])),
    ('a', "select to_regclass('n2_a2'), to_regclass('n3'), to_regclass('n3_x_key'), to_regclass('n2_key_named'), to_regclass('n2_a')", Rows(&["~ | ~ | ~ | n2_key_named | n2_a"])),
    ('a', "create index n2_a2 on n2 (a, id)", Done),
    ('a', "select pg_get_indexdef('n2_a2'::regclass)", Rows(&["CREATE INDEX n2_a2 ON public.n2 USING btree (a, id)"])),
    ('b', "select to_regclass('n2_a'), to_regclass('n2'), to_regclass('base_v')", Rows(&["~ | ~ | base_v"])),
    ('b', "create index base_id_v on base (id, v)", Done),
    ('a', "alter index n2_a rename to n2_renamed", Done),
    ('a', "select to_regclass('n2_a'), to_regclass('n2_renamed')", Rows(&["~ | n2_renamed"])),
    ('a', "drop index n2_a2", Done),
    ('a', "select indexname from pg_indexes where tablename = 'n2' order by 1", Rows(&["n2_key_named", "n2_renamed"])),
    ('a', "commit", Done),
    ('b', "select indexname, tablename from pg_indexes where schemaname = 'public' order by 1", Rows(&["base_id_v | base", "base_pkey | base", "base_v | base", "n2_key_named | n2", "n2_renamed | n2"])),
    ('b', "drop index n2_renamed", Done),
    ('a', "select to_regclass('n2_renamed')", Rows(&["~"])),
    ('a', "drop index n2_renamed", Error("42704", r#"index "n2_renamed" does not exist"#)),
    ('a', "begin", Done),
    ('a', "drop table n2", Done),
    ('a', "select to_regclass('n2'), to_regclass('n2_key_named')", Rows(&["~ | ~"])),
    ('a', "create table n2 (id int, a int)", Done),
    ('a', "create index n2_key_named on n2 (a)", Done),
    ('a', "select pg_get_indexdef('n2_key_named'::regclass)", Rows(&["CREATE INDEX n2_key_named ON public.n2 USING btree (a)"])),
    ('a', "commit", Done),
    ('a', "select pg_get_indexdef('n2_key_named'::regclass)", Rows(&["CREATE INDEX n2_key_named ON public.n2 USING btree (a)"])),
    ('a', "create index base_v on n2 (a)", Error("42P07", r#"relation "base_v" already exists"#)),
    ('a', "create index if not exists base_v on n2 (a)", Done),
    ('a', "create table part (k int, v int) partition by range (k)", Done),
    ('a', "create table part_1 partition of part for values from (0) to (10)", Done),
    ('a', "begin", Done),
    ('a', "create index part_v on part (v)", Done),
    ('a', "select to_regclass('part_1_v_idx')", Rows(&["part_1_v_idx"])),
    ('a', "create table part_2 partition of part for values from (10) to (20)", Done),
    ('a', "select to_regclass('part_2_v_idx')", Rows(&["part_2_v_idx"])),
    ('a', "commit", Done),
    ('b', "select to_regclass('part_2_v_idx'), to_regclass('part_1_v_idx')", Rows(&["part_2_v_idx | part_1_v_idx"])),
    ('a', "create schema s", Done),
    ('a', "begin", Done),
    ('a', "create table s.q (id int primary key, z int)", Done),
    ('a', "create index q_z on s.q (z)", Done),
    ('a', "select to_regclass('q_z'), to_regclass('s.q_z'), to_regclass('s.q_pkey')", Rows(&["~ | s.q_z | s.q_pkey"])),
    ('a', "create index q_z on base (v)", Done),
    ('a', "select to_regclass('q_z'), to_regclass('s.q_z')", Rows(&["q_z | s.q_z"])),
    ('a', "drop schema s cascade", Done),
    ('a', "select to_regclass('q_z'), to_regclass('s.q_z'), to_regclass('s.q')", Rows(&["q_z | ~ | ~"])),
    ('a', "commit", Done),
    ('a', "begin", Done),
    ('a', "alter table base add column w int", Done),
    ('a', "create index base_w on base (w)", Done),
    ('a', "alter table base drop column w", Done),
    ('a', "select to_regclass('base_w')", Rows(&["~"])),
    ('a', "alter table base add constraint base_uq unique (v)", Done),
    ('a', "select indexname from pg_indexes where tablename = 'base' order by 1", Rows(&["base_id_v", "base_pkey", "base_uq", "base_v", "q_z"])),
    ('a', "select conname, contype from pg_constraint where conrelid = 'base'::regclass order by 1", Rows(&["base_pkey | p", "base_uq | u"])),
    ('a', "rollback", Done),
    ('a', "select indexname from pg_indexes where tablename = 'base' order by 1", Rows(&["base_id_v", "base_pkey", "base_v", "q_z"])),
    ('a', "begin", Done),
    ('a', "create type mood as enum ('a', 'b')", Done),
    ('a', "create table m (x mood)", Done),
    ('a', "insert into m values ('a')", Done),
    ('a', "savepoint t", Done),
    ('a', "alter type mood rename value 'a' to 'aa'", Done),
    ('a', "select x from m", Rows(&["aa"])),
    ('a', "rollback to t", Done),
    ('a', "select x from m", Rows(&["a"])),
    ('a', "create domain dom as int check (value > 0)", Done),
    ('a', "select (-1)::dom", Error("23514", r#"value for domain dom violates check constraint "dom_check""#)),
    ('a', "rollback", Done),
    ('a', "select to_regtype('mood'), to_regtype('dom')", Rows(&["~ | ~"])),
    ('a', "create table parent (id int primary key)", Done),
    ('a', "create table child (pid int references parent)", Done),
    ('a', "create table inh () inherits (base)", Done),
    ('a', "drop table parent", Error("2BP01", "cannot drop table parent because other objects depend on it")),
    ('a', "drop table base", Error("2BP01", "cannot drop table base because other objects depend on it")),
    ('a', "begin", Done),
    ('a', "drop table child", Done),
    ('a', "drop table parent", Done),
    ('a', "drop table inh", Done),
    ('a', "drop table base", Done),
    ('a', "select relname from pg_class where relnamespace = 'public'::regnamespace order by 1", Rows(&["n2", "n2_key_named", "part", "part_1", "part_1_v_idx", "part_2", "part_2_v_idx", "part_v"])),
    ('a', "commit", Done),
    ('b', "select relname from pg_class where relnamespace = 'public'::regnamespace order by 1", Rows(&["n2", "n2_key_named", "part", "part_1", "part_1_v_idx", "part_2", "part_2_v_idx", "part_v"])),
    ('b', "select * from base", Error("42P01", r#"relation "base" does not exist"#)),
    ('a', "create type ty1 as enum ('x', 'y')", Done),
    ('b', "select typname, typtype, typowner::regrole, typacl, typrelid, typarray <> 0 from pg_type where typname like 'ty%' order by 1", Rows(&["ty1 | e | postgres | ~ | 0 | t"])),
    ('a', "select typname, typtype, typowner::regrole, typacl from pg_type where typname like '%ty1' order by 1", Rows(&["_ty1 | b | postgres | ~", "ty1 | e | postgres | ~"])),
    ('b', "revoke usage on type ty1 from public", Done),
    ('a', "select typname, typacl from pg_type where typname like 'ty%' order by 1", Rows(&["ty1 | {postgres=U/postgres}"])),
    ('b', "grant usage on type ty1 to public", Done),
    ('a', "select typname, typacl from pg_type where typname like 'ty%' order by 1", Rows(&["ty1 | {postgres=U/postgres,=U/postgres}"])),
    ('a', "begin", Done),
    ('a', "create type ty2 as (x int, y ty1)", Done),
    ('a', "select typname, typtype, typowner::regrole, (select count(*) from pg_attribute where attrelid = typrelid) from pg_type where typname like 'ty%' order by 1", Rows(&["ty1 | e | postgres | 0", "ty2 | c | postgres | 2"])),
    ('b', "select typname, typtype from pg_type where typname like 'ty%' order by 1", Rows(&["ty1 | e"])),
    ('a', "select '(1,x)'::ty2", Rows(&["(1,x)"])),
    ('b', "select '(1,x)'::ty2", Error("42704", r#"type "ty2" does not exist"#)),
    ('a', "rollback", Done),
    ('a', "select typname, typtype from pg_type where typname like 'ty%' order by 1", Rows(&["ty1 | e"])),
    ('a', "select '(1,x)'::ty2", Error("42704", r#"type "ty2" does not exist"#)),
    ('b', "create table ty_t (x ty1, y int)", Done),
    ('a', "select t.typname, t.typtype, t.typowner::regrole, c.relname from pg_type t left join pg_class c on c.oid = t.typrelid where t.typname like '%ty%t' order by 1", Rows(&["_ty_t | b | postgres | ~", "ty_t | c | postgres | ty_t"])),
    ('a', "alter type ty1 rename to ty3", Done),
    ('b', "select typname, typtype from pg_type where typname like 'ty%' order by 1", Rows(&["ty3 | e", "ty_t | c"])),
    ('b', "select 'x'::ty3", Rows(&["x"])),
    ('b', "select 'x'::ty1", Error("42704", r#"type "ty1" does not exist"#)),
    ('b', "create schema tys", Done),
    ('b', "create type tys.ty3 as enum ('q')", Done),
    ('a', "select n.nspname, t.typname, pg_type_is_visible(t.oid) from pg_type t join pg_namespace n on n.oid = t.typnamespace where t.typname = 'ty3' order by 1", Rows(&["public | ty3 | t", "tys | ty3 | f"])),
    ('b', "set search_path = tys, public", Done),
    ('b', "select n.nspname, t.typname, pg_type_is_visible(t.oid) from pg_type t join pg_namespace n on n.oid = t.typnamespace where t.typname = 'ty3' order by 1", Rows(&["public | ty3 | f", "tys | ty3 | t"])),
    ('b', "select 'q'::ty3", Rows(&["q"])),
    ('a', "select 'q'::ty3", Error("22P02", r#"invalid input value for enum ty3: "q""#)),
    ('b', "reset search_path", Done),
    ('a', "create domain ty_d as ty3 check (value <> 'y')", Done),
    ('b', "select 'y'::ty_d", Error("23514", r#"value for domain ty_d violates check constraint "ty_d_check""#)),
    ('b', "select typname, typbasetype::regtype from pg_type where typname like 'ty%' and typtype = 'd'", Rows(&["ty_d | ty3"])),
    ('b', "drop type ty3", Error("2BP01", "cannot drop type ty3 because other objects depend on it")),
    ('b', "drop domain ty_d", Done),
    ('a', "select typname from pg_type where typname like 'ty%' and typtype in ('e', 'd') order by 1", Rows(&["ty3", "ty3"])),
    ('b', "drop type ty3 cascade", Done),
    ('a', "select column_name from information_schema.columns where table_name = 'ty_t'", Rows(&["y"])),
];

async fn wrong_answer(client: &Client, sql: &str, expected: &Expected) -> Option<String> {
    let expected = match expected {
        Rows(rows) => Answer::Rows(rows.iter().map(|r| (*r).to_string()).collect()),
        Done => Answer::Done,
        Error(code, message) => Answer::Error(code, message),
    };
    let result = client.simple_query(sql).await;
    let got = match &result {
        Ok(messages) => {
            let described = messages
                .iter()
                .any(|m| matches!(m, SimpleQueryMessage::RowDescription(_)));
            let rows = messages.iter().filter_map(|m| match m {
                SimpleQueryMessage::Row(r) => Some(
                    (0..r.len())
                        .map(|i| r.get(i).unwrap_or("~"))
                        .collect::<Vec<_>>()
                        .join(" | "),
                ),
                _ => None,
            });
            if described {
                Answer::Rows(rows.collect())
            } else {
                Answer::Done
            }
        }
        Err(e) => {
            let e = e.as_db_error().unwrap_or_else(|| panic!("{sql}: {e}"));
            Answer::Error(e.code().code(), e.message())
        }
    };
    (got != expected).then(|| format!("{sql}\n  expected {expected:?}\n  got      {got:?}"))
}

#[test]
fn catalog_reads_beside_ddl_answer_as_postgresql_does() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    let wrong: Vec<String> = rt.block_on(async {
        let mut sessions = Vec::new();
        for _ in 0..2 {
            let (client, connection) =
                tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
                    .await
                    .expect("connect");
            sessions.push((client, tokio::spawn(connection), false));
        }
        let mut wrong = Vec::new();
        for (who, sql, expected) in STEPS {
            let (client, _, in_block) = &mut sessions[usize::from(*who == 'b')];
            if *in_block {
                client.batch_execute("savepoint keep_").await.expect("keep");
            }
            wrong.extend(
                wrong_answer(client, sql, expected)
                    .await
                    .map(|w| format!("{who}: {w}")),
            );
            if *in_block && matches!(expected, Error(..)) {
                client
                    .batch_execute("rollback to keep_")
                    .await
                    .expect("back to the savepoint");
            }
            match *sql {
                "begin" => *in_block = true,
                "commit" | "rollback" => *in_block = false,
                _ => {}
            }
        }
        for (client, connection, _) in sessions {
            drop(client);
            connection.await.expect("join").expect("connection");
        }
        wrong
    });
    server.stop();
    assert!(
        wrong.is_empty(),
        "{} of {} differ:\n{}",
        wrong.len(),
        STEPS.len(),
        wrong.join("\n")
    );
}
