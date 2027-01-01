//! A FROM-subquery, view or CTE merged into the query over it
//! (`pull_up_subqueries`, `prepjointree.rs` in the planner), and the
//! conditions moved into one that is not (`subquery_push_qual`): the same
//! rows, column names and types, and errors as PostgreSQL 15.20, whose
//! answers these are.
//!
//! An asyncpg connection's first use of an enum, composite or domain type
//! ran a query whose subquery computed an aggregate for every type of the
//! database, and took seconds. What runs, and what does not, shows in the
//! errors: `100 / (a - 20)` divides by zero in the rows a merged subquery's
//! condition leaves out, and in an output nothing reads.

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

/// What PostgreSQL answers.
#[derive(Debug, PartialEq)]
enum Answer {
    /// The columns' names and types, and the rows as text, NULL as `~`.
    Rows(String, Vec<String>),
    /// The SQLSTATE and the message.
    Error(String, String),
}

fn failed(e: &tokio_postgres::Error, sql: &str) -> Answer {
    let e = e.as_db_error().unwrap_or_else(|| panic!("{sql}: {e}"));
    Answer::Error(e.code().code().to_string(), e.message().to_string())
}

/// `sql`'s columns as the extended protocol describes them and its rows as
/// the simple one prints them.
async fn answer(client: &Client, sql: &str) -> Answer {
    let columns = match client.prepare(sql).await {
        Ok(s) => s
            .columns()
            .iter()
            .map(|c| format!("{} {}", c.name(), c.type_().name()))
            .collect::<Vec<_>>()
            .join(", "),
        Err(e) => return failed(&e, sql),
    };
    let messages = match client.simple_query(sql).await {
        Ok(m) => m,
        Err(e) => return failed(&e, sql),
    };
    let rows = messages
        .iter()
        .filter_map(|m| match m {
            SimpleQueryMessage::Row(r) => Some(
                (0..r.len())
                    .map(|i| r.get(i).unwrap_or("~"))
                    .collect::<Vec<_>>()
                    .join(" | "),
            ),
            _ => None,
        })
        .collect();
    Answer::Rows(columns, rows)
}

enum Expected {
    Rows(&'static str, &'static [&'static str]),
    Error(&'static str, &'static str),
}
use Expected::{Error, Rows};

const SETUP: &str = r#"
create table t(id int primary key, a int, b text, c numeric(8,2));
insert into t values (1,10,'x',1.50),(2,20,'y',null),(3,null,'z',3.25),(4,20,null,4.00);
create table u(id int primary key, t_id int, d text, e varchar(5));
insert into u values (1,1,'one','aa'),(2,1,'uno','bb'),(3,2,'two',null),(4,9,'nine','cc');
create sequence sq;
create type col as enum ('red','green');
create table en(id int, k col, arr int[]);
insert into en values (1,'green','{1,2}'),(2,'red','{3}');
create view vw as select id, a+1 as a1 from t;
create table ev(k int, v int);
insert into ev values (1,1),(1,2),(2,5),(null,7);
create function vol(i int) returns int language plpgsql volatile as $$ begin return i; end $$;
create function stab(i int) returns int language sql stable as $$ select i+100 $$;
create view vg as select a, count(*) n from t group by a;
create view vb with (security_barrier) as select id, a from t where a > 5;
create view vn as select id, a1 + 1 as a2 from vw;
"#;

const CASES: &[(&str, Expected)] = &[
    ("select * from (select id, a+1 as x, b from t) s where x = 21 order by id", Rows("id int4, x int4, b text", &["2 | 21 | y", "4 | 21 | ~"])),
    ("select s.* from (select id, a+1 as x, b from t) s where s.id = 2", Rows("id int4, x int4, b text", &["2 | 21 | y"])),
    ("select x from (select id as x, (select count(*) from u where u.t_id = t.id) as n from t) s where x = 1", Rows("x int4", &["1"])),
    ("select n, x from (select id as x, (select count(*) from u where u.t_id = t.id) as n from t) s where n > 0 order by x", Rows("n int8, x int4", &["2 | 1", "1 | 2"])),
    ("select s.x, s.y from (select id x, random() y from t) s where s.y = s.y and s.x<0", Rows("x int4, y float8", &[])),
    ("select count(*) from (select id, nextval('sq') n from t) s where id = 1", Rows("count int8", &["1"])),
    ("select nextval('sq') > 0, currval('sq')", Rows("?column? bool, currval int8", &["t | 2"])),
    ("select count(*) from (select id, vol(id) n from t) s where n = 1", Rows("count int8", &["1"])),
    ("select * from (select id, generate_series(1,2) g from t) s where g = 2 order by id", Rows("id int4, g int4", &["1 | 2", "2 | 2", "3 | 2", "4 | 2"])),
    ("select * from (select id from t limit 2) s where id > 1", Rows("id int4", &["2"])),
    ("select * from (select id from t order by id offset 1) s where id > 1 order by 1", Rows("id int4", &["2", "3", "4"])),
    ("select * from (select distinct a from t) s where a > 10", Rows("a int4", &["20"])),
    ("select * from (select distinct on (a) a, id from t order by a, id) s where id > 1 order by 1", Rows("a int4, id int4", &["20 | 2", "~ | 3"])),
    ("select * from (select a, count(*) n from t group by a) s where n = 2", Rows("a int4, n int8", &["20 | 2"])),
    ("select * from (select count(*) n from t where id > 100) s where n = 0", Rows("n int8", &["0"])),
    ("select * from (select id, row_number() over (order by id) r from t) s where id > 2 order by 1", Rows("id int4, r int8", &["3 | 3", "4 | 4"])),
    ("select * from (select id from t union all select id from u) s where id = 4", Rows("id int4", &["4", "4"])),
    ("select * from (select id from t union select id from u) s where id = 4", Rows("id int4", &["4"])),
    ("select * from (select id from t intersect select id from u) s where id = 4", Rows("id int4", &["4"])),
    ("select * from (values (1,'a'),(2,'b')) s(i,j) where i = 2", Rows("i int4, j text", &["2 | b"])),
    ("select * from (select 1 as one) s where one = 1", Rows("one int4", &["1"])),
    ("select * from (select 1 as one) s, t where t.id = s.one", Rows("one int4, id int4, a int4, b text, c numeric", &["1 | 1 | 10 | x | 1.50"])),
    ("select t.id, s.d, s.k from t left join (select t_id, d, 1 as k from u) s on s.t_id = t.id order by 1,2", Rows("id int4, d text, k int4", &["1 | one | 1", "1 | uno | 1", "2 | two | 1", "3 | ~ | ~", "4 | ~ | ~"])),
    ("select t.id, s.d from t left join (select t_id, d from u) s on s.t_id = t.id order by 1,2", Rows("id int4, d text", &["1 | one", "1 | uno", "2 | two", "3 | ~", "4 | ~"])),
    ("select t.id, s.d, s.n from t left join (select t_id, d, coalesce(e,'none') n from u) s on s.t_id = t.id order by 1,2", Rows("id int4, d text, n varchar", &["1 | one | aa", "1 | uno | bb", "2 | two | none", "3 | ~ | ~", "4 | ~ | ~"])),
    ("select t.id, s.d from t left join (select t_id, d from u where id > 1) s on s.t_id = t.id order by 1,2", Rows("id int4, d text", &["1 | uno", "2 | two", "3 | ~", "4 | ~"])),
    ("select t.id, s.d from t left join (select u.t_id, u.d from u join t t2 on t2.id = u.t_id where u.id > 1) s on s.t_id = t.id order by 1,2", Rows("id int4, d text", &["1 | uno", "2 | two", "3 | ~", "4 | ~"])),
    ("select s.id, s.k, u.d from (select id, 5 as k from t where a = 20) s left join u on u.t_id = s.id order by 1,3", Rows("id int4, k int4, d text", &["2 | 5 | two", "4 | 5 | ~"])),
    ("select s.id, s.k, u.d from u right join (select id, 5 as k from t where a = 20) s on u.t_id = s.id order by 1,3", Rows("id int4, k int4, d text", &["2 | 5 | two", "4 | 5 | ~"])),
    ("select s.id, s.k, u.d from u left join (select id, 5 as k from t where a = 10) s on u.t_id = s.id order by 1,3", Rows("id int4, k int4, d text", &["1 | 5 | one", "1 | 5 | uno", "~ | ~ | nine", "~ | ~ | two"])),
    ("select s.id, s.k, u.d from u full join (select id, 5 as k from t where a = 20) s on u.t_id = s.id order by 1,3", Rows("id int4, k int4, d text", &["2 | 5 | two", "4 | 5 | ~", "~ | ~ | nine", "~ | ~ | one", "~ | ~ | uno"])),
    ("select s.id, u.d from u full join (select id from t) s on u.t_id = s.id order by 1,2", Rows("id int4, d text", &["1 | one", "1 | uno", "2 | two", "3 | ~", "4 | ~", "~ | nine"])),
    ("select s from (select id, b from t) s order by s.id", Rows("s record", &["(1,x)", "(2,y)", "(3,z)", "(4,)"])),
    ("select s.id, s from (select id, b from t where id < 3) s order by 1", Rows("id int4, s record", &["1 | (1,x)", "2 | (2,y)"])),
    ("select row_to_json(s) from (select id, b as bb from t) s order by s.id", Rows("row_to_json json", &[r#"{"id":1,"bb":"x"}"#, r#"{"id":2,"bb":"y"}"#, r#"{"id":3,"bb":"z"}"#, r#"{"id":4,"bb":null}"#])),
    ("select count(s) from (select id, b from t) s", Rows("count int8", &["4"])),
    ("select s.id, l.n from (select id, a from t) s, lateral (select count(*) n from u where u.t_id = s.id) l order by 1", Rows("id int4, n int8", &["1 | 2", "2 | 1", "3 | 0", "4 | 0"])),
    ("select s.id, l.d from (select id, a from t) s left join lateral (select d from u where u.t_id = s.id order by d limit 1) l on true order by 1", Rows("id int4, d text", &["1 | one", "2 | two", "3 | ~", "4 | ~"])),
    ("select s.id, l.w from (select id, a from t) s, lateral (select s.a * 2 as w) l order by 1", Rows("id int4, w int4", &["1 | 20", "2 | 40", "3 | ~", "4 | 40"])),
    ("select s.id, g from (select id, a from t) s, generate_series(1, s.id) g where s.id < 3 order by 1,2", Rows("id int4, g int4", &["1 | 1", "2 | 1", "2 | 2"])),
    ("select s.id from (select id, a+1 q from t) s where exists (select 1 from u where u.t_id = s.id and s.q > 1) order by 1", Rows("id int4", &["1", "2"])),
    ("select s.id, (select max(d) from u where u.t_id = s.id) from (select id from t) s order by 1", Rows("id int4, max text", &["1 | uno", "2 | two", "3 | ~", "4 | ~"])),
    ("select s.q, (select max(d) from u where u.t_id = s.q) from (select id+0 as q from t) s order by 1", Rows("q int4, max text", &["1 | uno", "2 | two", "3 | ~", "4 | ~"])),
    ("select s.id from (select id, a from t) s where s.a in (select a from t where id = 2) order by 1", Rows("id int4", &["2", "4"])),
    ("select * from (select id, a from t) s where id = 1 for update", Rows("id int4, a int4", &["1 | 10"])),
    ("select * from (select id, a from t for update) s where id = 1", Rows("id int4, a int4", &["1 | 10"])),
    ("select * from (select id, a from t) s where id = 1 for update of s", Rows("id int4, a int4", &["1 | 10"])),
    ("select * from (select id, a from t) s where id = 1 for update of t", Error("42P01", r#"relation "t" in FOR UPDATE clause not found in FROM clause"#)),
    ("with recursive r(id, depth) as (select id, 1 from (select id, a+1 x from t) s where x = 11 union all select s.id, r.depth+1 from r join (select id, t_id, upper(d) ud from u) s on s.t_id = r.id where r.depth < 3) select * from r order by 2,1", Rows("id int4, depth int4", &["1 | 1", "1 | 2", "2 | 2", "1 | 3", "2 | 3", "3 | 3"])),
    ("with recursive r(n) as (select 1 union all select s.m from (select n+1 as m from r) s where s.m < 5) select * from r", Rows("n int4", &["1", "2", "3", "4"])),
    ("with c as (select id, a+1 x from t) select * from c where x = 11", Rows("id int4, x int4", &["1 | 11"])),
    ("with c as materialized (select id, a+1 x from t) select * from c where x = 11", Rows("id int4, x int4", &["1 | 11"])),
    ("with c as not materialized (select id, a+1 x from t) select c1.x, c2.x from c c1 join c c2 on c1.id = c2.id order by 1", Rows("x int4, x int4", &["11 | 11", "21 | 21", "21 | 21", "~ | ~"])),
    ("select * from vw where a1 = 21 order by id", Rows("id int4, a1 int4", &["2 | 21", "4 | 21"])),
    ("select v.a1, s.q from vw v join (select id, b as q from t) s on s.id = v.id order by v.id", Rows("a1 int4, q text", &["11 | x", "21 | y", "~ | z", "21 | ~"])),
    ("select t.id from (select t.id from t where t.a = 20) s join t on t.id = s.id order by 1", Rows("id int4", &["2", "4"])),
    ("select t.id, s.b from (select t.id, t.b from t join u on u.t_id = t.id) s join t on t.id = s.id order by 1,2", Rows("id int4, b text", &["1 | x", "1 | x", "2 | y"])),
    ("select s.id from (select id from (select id, a from t where a > 5) q where a = 20) s where s.id = 4", Rows("id int4", &["4"])),
    ("select a from (select id from t) s", Error("42703", r#"column "a" does not exist"#)),
    ("select s.a from (select id from t) s", Error("42703", "column s.a does not exist")),
    ("select t.id from (select id from t) s", Error("42P01", r#"missing FROM-clause entry for table "t""#)),
    ("select id from (select id, id from t) s", Error("42702", r#"column reference "id" is ambiguous"#)),
    ("select * from (select id, id from t) s where true", Rows("id int4, id int4", &["1 | 1", "2 | 2", "3 | 3", "4 | 4"])),
    ("select s.id from (select id, nosuch from t) s", Error("42703", r#"column "nosuch" does not exist"#)),
    ("select s.id from (select id, a + 'z' as bad from t) s", Error("22P02", r#"invalid input syntax for type integer: "z""#)),
    ("select s.id from (select id, 1/0 as bad from t) s order by 1", Rows("id int4", &["1", "2", "3", "4"])),
    ("select s.bad from (select id, 1/0 as bad from t) s order by 1", Error("22012", "division by zero")),
    ("select s.id from (select id, 1/(a-20) as bad from t) s where s.id = 1", Rows("id int4", &["1"])),
    ("select s.bad from (select id, 100/(a-20) as bad from t where a <> 20) s", Rows("bad int4", &["-10"])),
    ("select lit, pg_typeof(lit) from (select 'abc' as lit, id from t) s where id = 1", Rows("lit text, pg_typeof regtype", &["abc | text"])),
    ("select nn, pg_typeof(nn) from (select null as nn, id from t) s where id = 1", Rows("nn text, pg_typeof regtype", &["~ | text"])),
    ("select lit || 1 from (select 'abc' as lit, id from t) s where id = 1", Rows("?column? text", &["abc1"])),
    ("select lit + 1 from (select '5' as lit, id from t) s where id = 1", Error("42883", "operator does not exist: text + integer")),
    ("select x, count(*) from (select a+1 as x, id from t) s group by x order by x", Rows("x int4, count int8", &["11 | 1", "21 | 2", "~ | 1"])),
    ("select x+1, count(*) from (select a+1 as x, id from t) s group by x order by 1", Rows("?column? int4, count int8", &["12 | 1", "22 | 2", "~ | 1"])),
    ("select x+1, count(*) from (select a+1 as x, id from t) s group by x+1 order by 1", Rows("?column? int4, count int8", &["12 | 1", "22 | 2", "~ | 1"])),
    ("select k, count(*) from (select 1 as k, id from t) s group by k", Rows("k int4, count int8", &["1 | 4"])),
    ("select k from (select 1 as k, id from t) s order by k, id", Rows("k int4", &["1", "1", "1", "1"])),
    ("select distinct k from (select 1 as k, id from t) s", Rows("k int4", &["1"])),
    ("select distinct x from (select a+1 as x, id from t) s order by x", Rows("x int4", &["11", "21", "~"])),
    ("select distinct on (x) x, id from (select a+1 as x, id from t) s order by x, id desc", Rows("x int4, id int4", &["11 | 1", "21 | 4", "~ | 3"])),
    ("select x, y from (select a+1 as x, a+1 as y, id from t) s group by x order by 1", Error("42803", r#"column "s.y" must appear in the GROUP BY clause or be used in an aggregate function"#)),
    ("select x, b from (select id as x, b from t) s group by x", Error("42803", r#"column "s.b" must appear in the GROUP BY clause or be used in an aggregate function"#)),
    ("select x, y, grouping(x,y), count(*) from (select a as x, b as y from t) s group by grouping sets ((x),(y),()) order by 1,2,3", Rows("x int4, y text, grouping int4, count int8", &["10 | ~ | 1 | 1", "20 | ~ | 1 | 2", "~ | x | 2 | 1", "~ | y | 2 | 1", "~ | z | 2 | 1", "~ | ~ | 1 | 1", "~ | ~ | 2 | 1", "~ | ~ | 3 | 4"])),
    ("select sum(x), avg(c) from (select a+1 as x, c from t) s", Rows("sum int8, avg numeric", &["53 | 2.9166666666666667"])),
    ("select sum(x) filter (where x > 15) from (select a+1 as x, c from t) s", Rows("sum int8", &["42"])),
    ("select id, sum(x) over (order by id) from (select a+1 as x, id from t) s order by id", Rows("id int4, sum int8", &["1 | 11", "2 | 32", "3 | 32", "4 | 53"])),
    ("select id, rank() over w from (select a+1 as x, id from t) s window w as (order by x) order by id", Rows("id int4, rank int8", &["1 | 1", "2 | 2", "3 | 4", "4 | 2"])),
    ("select c, pg_typeof(c) from (select c from t) s order by 1", Rows("c numeric, pg_typeof regtype", &["1.50 | numeric", "3.25 | numeric", "4.00 | numeric", "~ | numeric"])),
    ("select d from (select c*2 as d from t) s where d = 3.00", Rows("d numeric", &["3.00"])),
    ("select e from (select e from u) s order by 1", Rows("e varchar", &["aa", "bb", "cc", "~"])),
    ("select id as a, a as id from (select id, a from t) s order by a", Rows("a int4, id int4", &["1 | 10", "2 | 20", "3 | ~", "4 | 20"])),
    ("select a from (select id as a from t) s order by a desc", Rows("a int4", &["4", "3", "2", "1"])),
    ("select a as b from (select a, b from t) s order by b", Rows("b int4", &["10", "20", "20", "~"])),
    ("select s.x from (select id x from t) s join (select t_id x, d from u) r on r.x = s.x where r.d = 'uno'", Rows("x int4", &["1"])),
    ("select * from (select id x from t) s join (select t_id x, d from u) r on r.x = s.x order by 1,3", Rows("x int4, x int4, d text", &["1 | 1 | one", "1 | 1 | uno", "2 | 2 | two"])),
    ("select * from (select id x from t) s join (select t_id x, d from u) r using (x) order by 1,2", Rows("x int4, d text", &["1 | one", "1 | uno", "2 | two"])),
    ("select * from (select id from t) s natural join u order by 1", Rows("id int4, t_id int4, d text, e varchar", &["1 | 1 | one | aa", "2 | 1 | uno | bb", "3 | 2 | two | ~", "4 | 9 | nine | cc"])),
    ("select * from (select id x from t) s cross join (select id y from u) r where x = 1 and y < 3 order by 2", Rows("x int4, y int4", &["1 | 1", "1 | 2"])),
    ("select x from (select id from t) s(x) where x = 3", Rows("x int4", &["3"])),
    ("select x, a from (select id, a from t) s(x) where x = 2", Rows("x int4, a int4", &["2 | 20"])),
    ("select * from (select id, a from t) s(x,y,z)", Error("42P10", r#"table "s" has 2 columns available but 3 columns specified"#)),
    ("select * from (select t.id, u.d from t, u where u.t_id = t.id) s where d = 'two'", Rows("id int4, d text", &["2 | two"])),
    ("select * from (select * from t join u on u.t_id = t.id) s(i) where d = 'two'", Rows("i int4, a int4, b text, c numeric, id int4, t_id int4, d text, e varchar", &["2 | 20 | y | ~ | 3 | 2 | two | ~"])),
    ("select * from (select * from t join u using (id)) s where id = 1", Rows("id int4, a int4, b text, c numeric, t_id int4, d text, e varchar", &["1 | 10 | x | 1.50 | 1 | one | aa"])),
    ("select * from (select k, arr from en) s where k = 'green'", Rows("k col, arr _int4", &["green | {1,2}"])),
    ("select k::text, arr[1] from (select k, arr from en) s where arr[1] = 3", Rows("k text, arr int4", &["red | 3"])),
    ("select * from (select k > 'red' as gt, id from en) s where gt", Rows("gt bool, id int4", &["t | 1"])),
    ("select stab(id) from (select id from t) s where id = 2", Rows("stab int4", &["102"])),
    ("select * from (select stab(id) q, id from t) s where q = 102", Rows("q int4, id int4", &["102 | 2"])),
    ("select * from (select id, case when a is null then 'nul' else 'val' end w from t) s where w = 'nul'", Rows("id int4, w text", &["3 | nul"])),
    ("select * from (select id, now() = now() as n from t) s where n and id = 1", Rows("id int4, n bool", &["1 | t"])),
    ("select * from (select id from t where a = 20) s where id = 2 or id = 4 or id = 1 order by 1", Rows("id int4", &["2", "4"])),
    ("select * from (select id from t where a = 20 or a = 10) s where id = 2 or id = 3 order by 1", Rows("id int4", &["2"])),
    ("select (s.x).id from (select t as x from t) s order by 1", Rows("id int4", &["1", "2", "3", "4"])),
    ("select tableoid::regclass, id from (select tableoid, id from t) s where id = 1", Rows("tableoid regclass, id int4", &["t | 1"])),
    ("select s.ctid from (select id from t) s", Error("42703", "column s.ctid does not exist")),
    ("select * from (select id from t) s where s.xmin is null", Error("42703", "column s.xmin does not exist")),
    ("select max(v), k from (select k, v from ev) s group by k order by k", Rows("max int4, k int4", &["2 | 1", "5 | 2", "7 | ~"])),
    ("select sum(m) from (select k, max(v) m from ev group by k) s", Rows("sum int8", &["14"])),
    ("select sum(w) from (select k*2 as w, v from ev) s group by v having sum(w) > 2 order by 1", Rows("sum int8", &["4"])),
    ("select array_agg(x order by x desc) from (select a+1 as x from t) s", Rows("array_agg _int4", &["{NULL,21,21,11}"])),
    ("select string_agg(w, ',' order by id) from (select id, upper(b) w from t) s", Rows("string_agg text", &["X,Y,Z"])),
    ("select * from (select id from t) s where id = any(array[1,3]) order by 1", Rows("id int4", &["1", "3"])),
    ("select * from (select id, b from t) s where b like 'x%'", Rows("id int4, b text", &["1 | x"])),
    ("select * from (select id from t) s limit 1", Rows("id int4", &["1"])),
    ("select * from (select id from t) s order by id desc limit 2", Rows("id int4", &["4", "3"])),
    ("select x from (select id as x from t) s order by 1 desc", Rows("x int4", &["4", "3", "2", "1"])),
    ("select x as y from (select id as x from t) s order by y desc", Rows("y int4", &["4", "3", "2", "1"])),
    ("select x as y from (select id as x from t) s order by -x", Rows("y int4", &["4", "3", "2", "1"])),
    ("update t set a = a from (select id as i from u) s where s.i = t.id and t.id = 1 returning t.id, s.i", Rows("id int4, i int4", &["1 | 1"])),
    ("insert into ev select id, x from (select id, a+1 as x from t) s where id = 99 returning *", Rows("k int4, v int4", &[])),
    ("select * from only (select 1) s", Error("42601", r#"syntax error at or near "select""#)),
    ("select s.id from (select id, a from t) as s(id, a) where a is null", Rows("id int4", &["3"])),
    ("select 1 from (select from t) s", Rows("?column? int4", &["1", "1", "1", "1"])),
    ("select count(*) from (select from t) s", Rows("count int8", &["4"])),
    ("select * from (select a.id from t a, t b where a.id = b.id) s, (select a.id as i2 from u a) r where s.id = r.i2 order by 1", Rows("id int4, i2 int4", &["1 | 1", "2 | 2", "3 | 3", "4 | 4"])),
    ("select * from (select id from t) s, (select id from t) r where s.id = r.id order by 1", Rows("id int4, id int4", &["1 | 1", "2 | 2", "3 | 3", "4 | 4"])),
    ("select id from (select id from t) s, (select id from t) r", Error("42702", r#"column reference "id" is ambiguous"#)),
    ("select * from (select id from t) s, (select id from t) s", Error("42712", r#"table name "s" specified more than once"#)),
    ("select * from (select id from t) t where t.id = 1", Rows("id int4", &["1"])),
    ("select * from (select id, b from t) t join u on u.t_id = t.id order by u.id", Rows("id int4, b text, id int4, t_id int4, d text, e varchar", &["1 | x | 1 | 1 | one | aa", "1 | x | 2 | 1 | uno | bb", "2 | y | 3 | 2 | two | ~"])),
    ("select * from (select id, (select d from u where u.t_id = t.id limit 1) q from t) s where q = 'two'", Rows("id int4, q text", &["2 | two"])),
    ("select * from (select id, (select d from u where u.t_id = t.id) q from t) s where id = 2", Rows("id int4, q text", &["2 | two"])),
    ("select * from (select id, (select d from u where u.t_id = t.id) q from t) s where id = 1", Error("21000", "more than one row returned by a subquery used as an expression")),
    ("select * from (select id, array(select d from u where u.t_id = t.id order by 1) q from t) s where id = 1", Rows("id int4, q _text", &["1 | {one,uno}"])),
    ("select s.q, x.q from (select id, a+1 q from t) s join (select id, a+2 q from t) x on x.id = s.id where s.q = 11", Rows("q int4, q int4", &["11 | 12"])),
    ("select pg_typeof(x) from (select a::bigint as x from t) s limit 1", Rows("pg_typeof regtype", &["bigint"])),
    (r#"select x from (select b collate "C" as x from t) s order by x"#, Rows("x text", &["x", "y", "z", "~"])),
    ("select * from (select id, b is null as n from t) s where not n order by 1", Rows("id int4, n bool", &["1 | f", "2 | f", "3 | f"])),
    ("select s.id from (select id from t where id in (select t_id from u)) s order by 1", Rows("id int4", &["1", "2"])),
    ("select s.id from (select id from t where not exists (select 1 from u where u.t_id = t.id)) s order by 1", Rows("id int4", &["3", "4"])),
    ("select * from (select id from t tablesample bernoulli (100)) s where id = 1", Rows("id int4", &["1"])),
    ("select k, sum(x) from (select 1 as k, a as x from t) s", Error("42803", r#"column "s.k" must appear in the GROUP BY clause or be used in an aggregate function"#)),
    ("select sum(k) from (select 1 as k, a as x from t) s", Rows("sum int8", &["4"])),
    ("select count(k) filter (where x > 10) from (select 1 as k, a as x from t) s", Rows("count int8", &["2"])),
    ("select y from (select a as x, a+1 as y from t) s group by x", Error("42803", r#"column "s.y" must appear in the GROUP BY clause or be used in an aggregate function"#)),
    ("select x, y from (select a+1 as x, (a+1)*2 as y from t) s group by x", Error("42803", r#"column "s.y" must appear in the GROUP BY clause or be used in an aggregate function"#)),
    ("select distinct x from (select a as x, a+1 as y from t) s order by y", Error("42P10", "for SELECT DISTINCT, ORDER BY expressions must appear in select list")),
    ("select x from (select a+1 as x, c from t) s group by x having sum(c) > 1 order by x", Rows("x int4", &["11", "21", "~"])),
    ("select x, sum(c) from (select date_trunc('day', now()) is null as x, c from t) s group by 1", Rows("x bool, sum numeric", &["f | 8.75"])),
    ("select b, sum(x) from (select id, b, a as x from t) s group by s.id order by s.id", Error("42803", r#"column "s.b" must appear in the GROUP BY clause or be used in an aggregate function"#)),
    ("select count(distinct x) from (select a+1 as x from t) s", Rows("count int8", &["2"])),
    ("select * from (select id, nextval('sq') as n from t) s where id = 99", Rows("id int4, n int8", &[])),
    ("select currval('sq') > 0", Rows("?column? bool", &["t"])),
    ("select s.id, r.id from (select id from t where a = 20) s full join (select id from u where d = 'two') r on r.id = s.id order by 1,2", Rows("id int4, id int4", &["2 | ~", "4 | ~", "~ | 3"])),
    ("select r.id, s.one from u r left join (select 1 as one, id from t) s on s.id = r.t_id order by 1", Rows("id int4, one int4", &["1 | 1", "2 | 1", "3 | 1", "4 | ~"])),
    ("select r.id, s.id is null as miss from u r left join (select id from t) s on s.id = r.t_id where s.id is null order by 1", Rows("id int4, miss bool", &["4 | t"])),
    ("select r.id, s.x from u r left join (select t.id, t.a+1 as x from t) s on s.id = r.t_id where s.x is null order by 1", Rows("id int4, x int4", &["4 | ~"])),
    ("select r.id, s.x from u r left join (select t.id, coalesce(t.a,0) as x from t) s on s.id = r.t_id order by 1", Rows("id int4, x int4", &["1 | 10", "2 | 10", "3 | 20", "4 | ~"])),
    ("select * from u r left join ((select id from t) s join (select id as i2, b from t) q on s.id = q.i2) on s.id = r.t_id order by r.id", Rows("id int4, t_id int4, d text, e varchar, id int4, i2 int4, b text", &["1 | 1 | one | aa | 1 | 1 | x", "2 | 1 | uno | bb | 1 | 1 | x", "3 | 2 | two | ~ | 2 | 2 | y", "4 | 9 | nine | cc | ~ | ~ | ~"])),
    ("select * from (select id, a from t) s left join (select t_id, max(d) m from u group by t_id) q on q.t_id = s.id where s.id < 3 order by 1", Rows("id int4, a int4, t_id int4, m text", &["1 | 10 | 1 | uno", "2 | 20 | 2 | two"])),
    (r#"select * from (select id as "Id", a as "select" from t) s where "Id" = 1"#, Rows("Id int4, select int4", &["1 | 10"])),
    ("select (select count(*) from (select id from u where u.t_id = t.id) s where s.id > 1) from t order by id", Rows("count int8", &["1", "1", "0", "0"])),
    ("select id from t where exists (select 1 from (select t_id, d || 'x' as dx from u) s where s.t_id = t.id and s.dx = 'unox')", Rows("id int4", &["1"])),
    ("select id, (select string_agg(s.dx, ',' order by s.dx) from (select t_id, d || 'x' as dx from u) s where s.t_id = t.id) from t order by id", Rows("id int4, string_agg text", &["1 | onex,unox", "2 | twox", "3 | ~", "4 | ~"])),
    ("select * from (select id, a from t) s where s = row(1,10)", Rows("id int4, a int4", &["1 | 10"])),
    ("select s.* from (select id, a from t) s group by s.id, s.a order by 1", Rows("id int4, a int4", &["1 | 10", "2 | 20", "3 | ~", "4 | 20"])),
    ("select coalesce(s.x, -1) from (select nullif(a,10) as x, id from t) s order by s.id", Rows("coalesce int4", &["-1", "20", "-1", "20"])),
    ("select * from (select g, g*2 as h from generate_series(1,3) g) s where h = 4", Rows("g int4, h int4", &["2 | 4"])),
    ("select * from (select n, o from unnest(array['a','b']) with ordinality as q(n,o)) s where o = 2", Rows("n text, o int8", &["b | 2"])),
    ("select * from (select id, a from t) s cross join lateral (select s.a+1 as z) l where z = 11", Rows("id int4, a int4, z int4", &["1 | 10 | 11"])),
    ("select s.bad from (select id, 100/(a-20) as bad from t) s where s.id = 1", Rows("bad int4", &["-10"])),
    ("select r.id, s.bad from u r join (select id, 100/(a-20) bad from t) s on s.id = r.t_id where s.id = 1 order by 1", Rows("id int4, bad int4", &["1 | -10", "2 | -10"])),
    ("with recursive w(id, bad, n) as (select id, bad, 1 from (select id, 100/(a-20) as bad from t) s where s.id = 1 union all select s.id, s.bad, n+1 from w, (select id, 100/(a-20) as bad from t) s where s.id = w.id and n < 3) select * from w order by n", Rows("id int4, bad int4, n int4", &["1 | -10 | 1", "1 | -10 | 2", "1 | -10 | 3"])),
    ("select bool_and(n = n), count(*) from (select nextval('sq') n from t) s", Rows("bool_and bool, count int8", &["t | 4"])),
    ("select r.id, s.bad from u r left join (select id, 100/(a-20) bad from t) s on s.id = r.t_id and s.id = 1 order by 1", Rows("id int4, bad int4", &["1 | -10", "2 | -10", "3 | ~", "4 | ~"])),
    ("select s.x, s.x from (select id, nextval('sq') > 0 as x from t where id = 1) s", Rows("x bool, x bool", &["t | t"])),
    ("select x from (select (select d from u where u.t_id = t.id) x, id from t) s where id = 2", Rows("x text", &["two"])),
    ("select q.x from (select s.x, s.id from (select id, 100/(a-20) as x from t) s) q where q.id = 1", Rows("x int4", &["-10"])),
    ("select s.x from (select u.id, 100/(t.a-20) as x from t, u where u.t_id = t.id) s, t where t.id = s.id and s.id = 1", Rows("x int4", &["-10"])),
    ("select distinct on (s.x) s.x from (select id, a+1 x from t) s, u where u.t_id = s.id order by s.x", Rows("x int4", &["11", "21"])),
    ("select s.id, s.id from (select id from t) s where s.id = 2", Rows("id int4, id int4", &["2 | 2"])),
    ("select 1 from (select id from t) s where s.id = 2", Rows("?column? int4", &["1"])),
    ("select count(*) from (select id, a from t) s join u on u.t_id = s.id and s.a = 10", Rows("count int8", &["2"])),
    ("select s.y from (select a as y from t) s where y is not null and s.y > 10 order by y", Rows("y int4", &["20", "20"])),
    ("select case when s.w then 'yes' else 'no' end from (select a is null as w, id from t) s order by s.id", Rows("case text", &["no", "no", "yes", "no"])),
    ("select s.a from (select a from t) s where s.a between 5 and 15", Rows("a int4", &["10"])),
    ("select s.r from (select (1, a) as r, id from t) s where s.id = 1", Rows("r record", &["(1,10)"])),
    ("select (s.r).f2 from (select row(1, a) as r, id from t) s where s.id = 1", Rows("f2 int4", &["10"])),
    ("select s.arr[2] from (select array[id, a] as arr, id from t) s where s.id = 1", Rows("arr int4", &["10"])),
    ("select s.j->>'k' from (select json_build_object('k', a) as j, id from t) s where s.id = 1", Rows("?column? text", &["10"])),
    ("select r.id, s.bad from u r left join (select id, 100/(a-20) bad from t) s on s.id = 1 and s.id = r.t_id order by 1", Rows("id int4, bad int4", &["1 | -10", "2 | -10", "3 | ~", "4 | ~"])),
    ("select r.id, s.bad from (select id, 100/(a-20) bad from t) s right join u r on s.id = r.t_id and s.id = 1 order by 1", Rows("id int4, bad int4", &["1 | -10", "2 | -10", "3 | ~", "4 | ~"])),
    ("select r.id, s.bad from u r left join (select id, 100/(a-20) bad from t) s on s.id = r.t_id where s.id = 1 order by 1", Rows("id int4, bad int4", &["1 | -10", "2 | -10"])),
    ("select s.id, s.bad, r.id from (select id, 100/(a-20) bad from t) s left join u r on s.id = r.t_id and s.id = 1 order by 1, 3", Error("22012", "division by zero")),
    ("select s.id, r.id from (select id, a from t) s full join u r on s.id = r.t_id and s.id = 1 order by 1, 2", Rows("id int4, id int4", &["1 | 1", "1 | 2", "2 | ~", "3 | ~", "4 | ~", "~ | 3", "~ | 4"])),
    ("select * from (select a, count(*) n, 100/(a-10) q from t group by a) s where a = 20", Rows("a int4, n int8, q int4", &["20 | 2 | 10"])),
    ("select * from (select a, count(*) n from t where 10/(a-20) < 5 group by a) s where a = 10", Rows("a int4, n int8", &["10 | 1"])),
    ("select * from (select a, sum(100/(a-20)) n from t group by a) s where a = 10", Rows("a int4, n int8", &["10 | -10"])),
    ("select * from (select a, sum(100/(a-20)) n from t group by a) s where a = 20", Error("22012", "division by zero")),
    ("select * from (select a, count(*) n from t group by a having count(*) > 1) s where a = 20", Rows("a int4, n int8", &["20 | 2"])),
    ("select * from (select a, count(*) n from t group by a) s where n = 2 and a = 20", Rows("a int4, n int8", &["20 | 2"])),
    ("select * from (select a, count(*) n from t group by a) s where a + n = 22", Rows("a int4, n int8", &["20 | 2"])),
    ("select * from (select count(*) n, 1 as one from t where id > 100) s where one = 2", Rows("n int8, one int4", &[])),
    ("select * from (select max(id) n from t having max(id) > 1) s where n > 100", Rows("n int4", &[])),
    ("select * from (select a, b, count(*) n from t group by grouping sets ((a), (b))) s where a = 20", Rows("a int4, b text, n int8", &["20 | ~ | 2"])),
    ("select * from (select a, count(*) n from t group by rollup (a)) s where a is null order by n", Rows("a int4, n int8", &["~ | 1", "~ | 4"])),
    ("select * from (select distinct a, b from t) s where b = 'y'", Rows("a int4, b text", &["20 | y"])),
    ("select * from (select distinct a, 100/(a-20) q from t) s where a = 10", Rows("a int4, q int4", &["10 | -10"])),
    ("select * from (select distinct on (a) a, id from t order by a, id desc) s where id = 2", Rows("a int4, id int4", &[])),
    ("select * from (select distinct on (a) a, id from t order by a, id desc) s where a = 20", Rows("a int4, id int4", &["20 | 4"])),
    ("select * from (select id, a, row_number() over (partition by a order by id) r from t) s where a = 20 order by id", Rows("id int4, a int4, r int8", &["2 | 20 | 1", "4 | 20 | 2"])),
    ("select * from (select id, a, row_number() over (partition by a order by id) r from t) s where id = 4", Rows("id int4, a int4, r int8", &["4 | 20 | 2"])),
    ("select * from (select id, a, row_number() over w r, count(*) over (partition by b) c from t window w as (partition by a order by id)) s where a = 20 order by id", Rows("id int4, a int4, r int8, c int8", &["2 | 20 | 1 | 1", "4 | 20 | 2 | 1"])),
    ("select * from (select id, a, 100/(a-20) z, rank() over (partition by a order by id) r from t) s where a = 10", Rows("id int4, a int4, z int4, r int8", &["1 | 10 | -10 | 1"])),
    ("select * from (select id, a from t union all select id, t_id from u) s where a = 1 order by id", Rows("id int4, a int4", &["1 | 1", "2 | 1"])),
    ("select * from (select id, 100/(a-20) q from t union all select id, t_id from u) s where id = 1 order by 2", Rows("id int4, q int4", &["1 | -10", "1 | 1"])),
    ("select * from (select id from t union select t_id from u) s where id = 9", Rows("id int4", &["9"])),
    ("select * from (select id from t except select id from u where id > 2) s where id = 3", Rows("id int4", &[])),
    ("select * from (select id, b from t except select id, d from u) s where id = 1", Rows("id int4, b text", &["1 | x"])),
    ("select * from (select b from t union all select e from u) s where b = 'x'", Rows("b text", &["x"])),
    ("select * from (select id from t union all select id from u limit 3) s where id = 4", Rows("id int4", &["4"])),
    ("select * from (select id, nextval('sq') n from t) s where id = 3 and n > 0 and n < 0", Rows("id int4, n int8", &[])),
    ("select currval('sq') > 0", Rows("?column? bool", &["t"])),
    ("select * from (select id, random() < 2 as r from t) s where id = 2", Rows("id int4, r bool", &["2 | t"])),
    ("select * from (select id, random() < 2 as r from t) s where r and id = 2", Rows("id int4, r bool", &["2 | t"])),
    ("select * from (select id, generate_series(1, 2) g from t) s where id = 2 order by g", Rows("id int4, g int4", &["2 | 1", "2 | 2"])),
    ("select * from (select id, a from t order by id limit 2) s where id = 2", Rows("id int4, a int4", &["2 | 20"])),
    ("select * from (select id, a from t order by a desc nulls last) s where a = 20 order by id", Rows("id int4, a int4", &["2 | 20", "4 | 20"])),
    ("select * from (values (1, 'a'), (2, 'b')) s(i, j) where i = 2 and j = 'b'", Rows("i int4, j text", &["2 | b"])),
    ("with c as (select id, nextval('sq') n from t) select id from c where id = 2", Rows("id int4", &["2"])),
    ("with c as materialized (select id, 100/(a-20) q from t) select * from c where id = 1", Error("22012", "division by zero")),
    ("select * from vw where id = 1", Rows("id int4, a1 int4", &["1 | 11"])),
    ("select w.id, w.a1, u.d from vw w join u on u.t_id = w.id where w.id = 1 order by u.id", Rows("id int4, a1 int4, d text", &["1 | 11 | one", "1 | 11 | uno"])),
    ("select w.id, w.a1, u.d from u left join vw w on u.t_id = w.id and w.id = 1 order by u.id", Rows("id int4, a1 int4, d text", &["1 | 11 | one", "1 | 11 | uno", "~ | ~ | two", "~ | ~ | nine"])),
    ("select * from vg where a = 20", Rows("a int4, n int8", &["20 | 2"])),
    ("select * from vg where n = 1 order by a", Rows("a int4, n int8", &["10 | 1", "~ | 1"])),
    ("select * from vb where id = 1", Rows("id int4, a int4", &["1 | 10"])),
    ("select * from vn where a2 = 22 and id = 2", Rows("id int4, a2 int4", &["2 | 22"])),
    ("select * from vw v1 join vw v2 on v1.id = v2.id where v1.id = 2", Rows("id int4, a1 int4, id int4, a1 int4", &["2 | 21 | 2 | 21"])),
    ("select * from (select * from vw where a1 > 11) s where id = 2", Rows("id int4, a1 int4", &["2 | 21"])),
    ("select id from vw where id = 1 or a1 = 21 order by id", Rows("id int4", &["1", "2", "4"])),
    ("select id from vw where id in (select t_id from u) order by id", Rows("id int4", &["1", "2"])),
    ("select id from vw where id = (select min(t_id) from u)", Rows("id int4", &["1"])),
    ("select vw.* from vw, u where vw.id = u.t_id and u.d = 'two'", Rows("id int4, a1 int4", &["2 | 21"])),
    ("select * from (select id, a from t) s where id = 1 and random() < 2", Rows("id int4, a int4", &["1 | 10"])),
    ("select * from (select id, count(*) over () c from t) s where id = 2", Rows("id int4, c int8", &["2 | 4"])),
    ("select * from (select a x, a y, count(*) c from t group by a) s where x = 20 and y = 20", Rows("x int4, y int4, c int8", &["20 | 20 | 2"])),
    ("select * from (select a + 1 x, count(*) c from t group by a + 1) s where x = 21", Rows("x int4, c int8", &["21 | 2"])),
    ("select * from (select a + 1 x, count(*) c from t group by 1) s where x = 21", Rows("x int4, c int8", &["21 | 2"])),
    ("select * from (select a + 1 x, count(*) c from t group by x) s where x = 21", Rows("x int4, c int8", &["21 | 2"])),
    ("select * from (select id, b, count(*) c from t group by id) s where b = 'x'", Rows("id int4, b text, c int8", &["1 | x | 1"])),
    ("select * from (select b as k, 'lit' as l, count(*) c from t group by b) s where l = 'lit' and k = 'x'", Rows("k text, l text, c int8", &["x | lit | 1"])),
    ("select * from (select e from u) s where e = 'aa'", Rows("e varchar", &["aa"])),
    ("select * from (select distinct e from u) s where e = 'aa'", Rows("e varchar", &["aa"])),
    ("select * from (select distinct c from t) s where c = 1.5", Rows("c numeric", &["1.50"])),
    ("select * from (select k, count(*) from en group by k) s where k = 'green'", Rows("k col, count int8", &["green | 1"])),
    ("select count(*) from (select id from t union all select t_id from u) s where id > 1", Rows("count int8", &["5"])),
    ("select * from (select id from t intersect select t_id from u) s where id = 2", Rows("id int4", &["2"])),
    ("select * from (select distinct id, (select count(*) from u where u.t_id = t.id) n from t) s where id = 1", Rows("id int4, n int8", &["1 | 2"])),
    ("select * from (select distinct id, (select count(*) from u where u.t_id = t.id) n from t) s where n = 1", Rows("id int4, n int8", &["2 | 1"])),
    ("select n.nspname, c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relname = 't' and n.nspname = 'public'", Rows("nspname name, relname name", &["public | t"])),
    ("select schemaname, tablename from pg_tables where tablename = 't'", Rows("schemaname name, tablename name", &["public | t"])),
    ("select table_name from information_schema.tables where table_name = 'u' and table_schema = 'public'", Rows("table_name name", &["u"])),
    ("select column_name from information_schema.columns where table_name = 'u' order by ordinal_position", Rows("column_name name", &["id", "t_id", "d", "e"])),
    // A LIMIT reading the rows outside its level.
    ("select o.id, l.id from t o cross join lateral (select id from t order by id limit o.id) l order by 1,2", Rows("id int4, id int4", &["1 | 1", "2 | 1", "2 | 2", "3 | 1", "3 | 2", "3 | 3", "4 | 1", "4 | 2", "4 | 3", "4 | 4"])),
    ("select o.id, l.id from t o cross join lateral (select id from t order by id limit least(2, o.id)) l order by 1,2", Rows("id int4, id int4", &["1 | 1", "2 | 1", "2 | 2", "3 | 1", "3 | 2", "4 | 1", "4 | 2"])),
    ("select o.id, l.id from t o cross join lateral (select id from t order by id offset o.id - 1 limit 1) l order by 1,2", Rows("id int4, id int4", &["1 | 1", "2 | 2", "3 | 3", "4 | 4"])),
    ("select o.id, l.id from (select distinct id, id + 1 as lim, a from t) o cross join lateral (select id from t order by id limit o.lim) l order by 1,2", Rows("id int4, id int4", &["1 | 1", "1 | 2", "2 | 1", "2 | 2", "2 | 3", "3 | 1", "3 | 2", "3 | 3", "3 | 4", "4 | 1", "4 | 2", "4 | 3", "4 | 4"])),
    ("with o as (select id, case when id = 1 then null else id - 1 end as remaining from t) select o.id, l.id from o cross join lateral (select q.id from (select id from t order by id limit least(2, o.remaining)) q order by 1 limit least(2, o.remaining)) l order by 1,2", Rows("id int4, id int4", &["1 | 1", "1 | 2", "2 | 1", "3 | 1", "3 | 2", "4 | 1", "4 | 2"])),
    ("select o.id, l.id from t o left join lateral (select id from t order by id limit o.id - 1) l on true order by 1,2", Rows("id int4, id int4", &["1 | ~", "2 | 1", "3 | 1", "3 | 2", "4 | 1", "4 | 2", "4 | 3"])),
    ("select o.id, l.id from t o cross join lateral (select id from t order by id limit o.id - 2) l", Error("2201W", "LIMIT must not be negative")),
    ("select o.id, l.id from t o cross join lateral (select id from t union all select 9 order by 1 limit o.id) l order by 1,2", Rows("id int4, id int4", &["1 | 1", "2 | 1", "2 | 2", "3 | 1", "3 | 2", "3 | 3", "4 | 1", "4 | 2", "4 | 3", "4 | 4"])),
    ("select o.id, l.n from t o cross join lateral (select count(*) n from (select 1 from t limit o.id) q) l order by 1", Rows("id int4, n int8", &["1 | 1", "2 | 2", "3 | 3", "4 | 4"])),
    ("select o.id, l.x from t o cross join lateral (select distinct a x from t order by a limit o.id) l order by 1,2", Rows("id int4, x int4", &["1 | 10", "2 | 10", "2 | 20", "3 | 10", "3 | 20", "3 | ~", "4 | 10", "4 | 20", "4 | ~"])),
    ("select o.id, l.x from t o cross join lateral (select row_number() over (order by id) x from t limit o.id) l order by 1,2", Rows("id int4, x int8", &["1 | 1", "2 | 1", "2 | 2", "3 | 1", "3 | 2", "3 | 3", "4 | 1", "4 | 2", "4 | 3", "4 | 4"])),
    ("select o.id, (select b.id from t b order by 1 limit 1 offset o.id - 1) from t o order by 1", Rows("id int4, id int4", &["1 | 1", "2 | 2", "3 | 3", "4 | 4"])),
    ("select o.id, (select b.id from t b order by 1 limit o.id) from t o", Error("21000", "more than one row returned by a subquery used as an expression")),
    ("select o.id, (select b.id from t b order by 1 limit 1 offset id - 1) from t o", Error("42P10", "argument of OFFSET must not contain variables")),
    ("select o.id from t o where exists (select 1 from t limit o.id - 1) order by 1", Rows("id int4", &["2", "3", "4"])),
    ("select o.id from t o where o.id in (select b.id from t b order by b.id desc limit o.id) order by 1", Rows("id int4", &["3", "4"])),
    ("select array(select b.id from t b order by 1 limit o.id) from t o order by 1", Rows("array _int4", &["{1}", "{1,2}", "{1,2,3}", "{1,2,3,4}"])),
    ("select o.id, l.id from t o cross join lateral (select id from t limit o.b) l", Error("42804", "argument of LIMIT must be type bigint, not type text")),
    ("select id from t limit id", Error("42P10", "argument of LIMIT must not contain variables")),
    ("select o.id from t o cross join lateral (select id from t x limit x.id) l", Error("42P10", "argument of LIMIT must not contain variables")),
];

#[test]
fn a_merged_subquery_answers_as_postgresql_does() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    let wrong: Vec<String> = rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
            .await
            .expect("connect");
        let connection = tokio::spawn(connection);
        client.batch_execute(SETUP).await.expect("setup");
        let mut wrong = Vec::new();
        for (sql, expected) in CASES {
            let expected = match expected {
                Rows(columns, rows) => Answer::Rows(
                    (*columns).to_string(),
                    rows.iter().map(|r| (*r).to_string()).collect(),
                ),
                Error(code, message) => Answer::Error((*code).to_string(), (*message).to_string()),
            };
            let got = answer(&client, sql).await;
            if got != expected {
                wrong.push(format!(
                    "{sql}\n  expected {expected:?}\n  got      {got:?}"
                ));
            }
        }
        drop(client);
        connection.await.expect("join").expect("connection");
        wrong
    });
    server.stop();
    assert!(
        wrong.is_empty(),
        "{} of {} differ:\n{}",
        wrong.len(),
        CASES.len(),
        wrong.join("\n")
    );
}

/// A merged view's tables are still read with its owner's rights, a
/// subquery's with the reader's, and a table's policies still hold
/// (PostgreSQL 16's answers).
#[test]
fn a_merged_view_keeps_its_owners_rights_and_policies() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    let denied = |message: &str| Answer::Error("42501".into(), message.into());
    let rows = |columns: &str, rows: &[&str]| {
        Answer::Rows(
            columns.into(),
            rows.iter().map(|r| (*r).to_string()).collect(),
        )
    };
    let cases = [
        (
            "select * from pv_v where id = 1",
            rows("id int4, u text", &["1 | X"]),
        ),
        (
            "select * from pv_n where id = 1",
            denied("permission denied for view pv_n"),
        ),
        (
            "select * from pv_i where id = 1",
            denied("permission denied for table pv_t"),
        ),
        (
            "select * from (select id from pv_t) x where id = 1",
            denied("permission denied for table pv_t"),
        ),
        (
            "select * from (select * from pv_r) x where id = 2",
            rows("id int4, o text", &[]),
        ),
        (
            "select * from (select * from pv_r) x where id = 1",
            rows("id int4, o text", &["1 | pv_b"]),
        ),
        (
            "select * from (select id, count(*) n from pv_r group by id) x where id = 2",
            rows("id int4, n int8", &[]),
        ),
        (
            "select * from pv_rv where id = 2",
            rows("id int4, o text", &["2 | z"]),
        ),
    ];
    rt.block_on(async {
        let dsn = server.dsn();
        let (owner, connection) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
            .await
            .expect("connect");
        let connection = tokio::spawn(connection);
        owner
            .batch_execute(
                "create role pv_b login;
                 create table pv_t (id int primary key, s text);
                 insert into pv_t values (1, 'x'), (2, 'y');
                 create view pv_v as select id, upper(s) u from pv_t;
                 create view pv_n as select id from pv_t;
                 create view pv_i with (security_invoker = true) as select id from pv_t;
                 grant select on pv_v, pv_i to pv_b;
                 create table pv_r (id int, o text);
                 insert into pv_r values (1, 'pv_b'), (2, 'z');
                 alter table pv_r enable row level security;
                 create policy pp on pv_r using (o = current_user);
                 grant select on pv_r to pv_b;
                 create view pv_rv as select * from pv_r;
                 grant select on pv_rv to pv_b;
                 set role pv_b",
            )
            .await
            .expect("setup");
        for (sql, expected) in &cases {
            assert_eq!(&answer(&owner, sql).await, expected, "{sql}");
        }
        drop(owner);
        connection.await.expect("join").expect("connection");
    });
    server.stop();
}

/// An untyped `$1` beside `IS DISTINCT FROM`, in `NULLIF`, and among an
/// aggregate's alternatives in `COALESCE` or `CASE` takes the type
/// PostgreSQL 15.20 describes it with: pgqueuer's queries describe the
/// first, and asyncpg encodes what it is told.
#[test]
fn an_untyped_parameter_is_described_with_its_partners_type() {
    let cases = [
        (
            "select a from m1 where u is distinct from $1",
            "uuid",
            "int4",
        ),
        (
            "select a from m1 where $1 is not distinct from d",
            "timestamptz",
            "int4",
        ),
        (
            "select a from m1 where v is distinct from $1",
            "text",
            "int4",
        ),
        (
            "select a from m1 where b is distinct from $1",
            "bpchar",
            "int4",
        ),
        (
            "select a from m1 where s is distinct from $1",
            "int2",
            "int4",
        ),
        (
            "select a from m1 where r is distinct from $1",
            "_int4",
            "int4",
        ),
        ("select nullif(a, $1) from m1", "int4", "int4"),
        ("select nullif($1, a) from m1", "int4", "int4"),
        ("select nullif($1, 1)", "int4", "int4"),
        ("select coalesce(min(a), $1) from m1", "int4", "int4"),
        ("select coalesce(max(v), $1) from m1", "text", "text"),
        ("select coalesce(max(n), $1) from m1", "text", "text"),
        ("select coalesce(max(r), $1) from m1", "_int4", "_int4"),
        ("select coalesce(max(s), $1) from m1", "int2", "int2"),
        ("select coalesce(count(*), $1) from m1", "int8", "int8"),
        (
            "select case when a = 1 then $1 else max(d) end from m1 group by a",
            "timestamptz",
            "timestamptz",
        ),
    ];
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    rt.block_on(async {
        let dsn = server.dsn();
        let (client, connection) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
            .await
            .expect("connect");
        let connection = tokio::spawn(connection);
        client
            .batch_execute(
                "create table m1 (a int, u uuid, d timestamptz, v varchar(5), n name, r int[],
                 b bpchar(3), s smallint)",
            )
            .await
            .expect("setup");
        for (sql, parameter, column) in cases {
            let statement = client.prepare(sql).await.expect(sql);
            assert_eq!(statement.params()[0].name(), parameter, "$1 of {sql}");
            assert_eq!(statement.columns()[0].type_().name(), column, "{sql}");
        }
        drop(client);
        connection.await.expect("join").expect("connection");
    });
    server.stop();
}

/// A CTE that a write in the same WITH reads, and the query too, is run
/// once for both (`ExecCteScan`), also where its body holds a subquery:
/// each half resolved that subquery for itself, and the two draws of
/// `nextval` joined to nothing (pgqueuer's enqueue returned no job).
#[test]
fn a_cte_read_by_a_write_and_by_the_query_runs_once() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    rt.block_on(async {
        let dsn = server.dsn();
        let (client, connection) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
            .await
            .expect("connect");
        let connection = tokio::spawn(connection);
        client
            .batch_execute("create table jobs (id bigserial primary key, ep text)")
            .await
            .expect("setup");
        let sql = "with input as materialized (
                 select nextval((select pg_get_serial_sequence('jobs', 'id'))) as id, ep, ord
                 from unnest($1::text[]) with ordinality as t(ep, ord)
             ), inserted as (
                 insert into jobs (id, ep) select id, ep from input order by ord returning id, ep
             ) select i.ord, ins.id, ins.ep from inserted ins join input i on i.id = ins.id
             where i.id in (select id from input) order by 1";
        for first in [1_i64, 3] {
            let rows = client
                .query(sql, &[&vec!["x", "y"]])
                .await
                .expect("enqueue")
                .iter()
                .map(|r| {
                    (
                        r.get::<_, i64>(0),
                        r.get::<_, i64>(1),
                        r.get::<_, String>(2),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                rows,
                [(1, first, "x".to_string()), (2, first + 1, "y".to_string())]
            );
        }
        drop(client);
        connection.await.expect("join").expect("connection");
    });
    server.stop();
}

/// `RETURNING q.*` of a write whose FROM holds a join is that item's
/// columns (PostgreSQL 15.20's answers). It was one column of the whole row,
/// and no column of it could be read from a WITH (pgqueuer's dequeue).
#[test]
fn a_returned_star_is_expanded_beside_a_join() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    let cases: [(&str, &str, &[&str]); 6] = [
        (
            "with c as (update rt q set b = 'u' from rt e left join rt f on f.id = e.id
             where q.id = e.id returning q.*) select id, b from c order by 1",
            "id int4, b text",
            &["1 | u", "2 | u", "3 | u"],
        ),
        (
            "update rt q set b = f.i::text from rt e join (values (1)) f(i) on f.i = e.id
             where q.id = e.id returning q.*",
            "id int4, b text",
            &["1 | 1"],
        ),
        (
            "update rt q set b = 'v' from rt e left join (values (1)) f(i) on f.i = e.id
             where q.id = e.id and q.id = 2 returning f.*, q.*",
            "i int4, id int4, b text",
            &["~ | 2 | v"],
        ),
        (
            "update rt q set b = 'w' from rt e left join (values (1)) f(i) on f.i = e.id
             where q.id = e.id and q.id = 2 returning *",
            "id int4, b text, id int4, b text, i int4",
            &["2 | w | 2 | v | ~"],
        ),
        (
            "update rt q set b = 'x' from rt e join rt f using (id)
             where q.id = e.id and q.id = 2 returning q.*, f.*",
            "id int4, b text, id int4, b text",
            &["2 | x | 2 | w"],
        ),
        (
            "delete from rt q using rt e left join rt f on f.id = e.id
             where q.id = e.id and q.id = 3 returning q.*, e.*",
            "id int4, b text, id int4, b text",
            &["3 | u | 3 | u"],
        ),
    ];
    rt.block_on(async {
        let dsn = server.dsn();
        let (client, connection) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
            .await
            .expect("connect");
        let connection = tokio::spawn(connection);
        client
            .batch_execute(
                "create table rt (id int, b text);
                 insert into rt values (1, 'a'), (2, 'b'), (3, 'c')",
            )
            .await
            .expect("setup");
        for (sql, columns, rows) in cases {
            let expected = Answer::Rows(
                columns.into(),
                rows.iter().map(|r| (*r).to_string()).collect(),
            );
            assert_eq!(answer(&client, sql).await, expected, "{sql}");
        }
        drop(client);
        connection.await.expect("join").expect("connection");
    });
    server.stop();
}

/// A call in a DEFAULT is resolved by what the calls inside it return
/// (PostgreSQL 15.20 accepts each, and refuses the last as written here).
/// The inner call was emptied first, and `timezone()` typed as text.
#[test]
fn a_default_resolves_a_call_by_its_inner_calls_type() {
    let dir = TempDir::new().expect("tempdir");
    let mut server = start(dir.path());
    let rt = Runtime::new().expect("runtime");
    rt.block_on(async {
        let dsn = server.dsn();
        let (client, connection) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
            .await
            .expect("connect");
        let connection = tokio::spawn(connection);
        client
            .batch_execute(
                "create table nested_default (
                    id int,
                    a timestamptz default date_trunc('sec', now() at time zone 'UTC'),
                    b float8 default date_part('year', timezone('UTC', '2020-06-01Z'::timestamptz)),
                    c int default length(upper(lower('Abc')))
                );
                 insert into nested_default (id) values (1)",
            )
            .await
            .expect("nested defaults");
        let row = client
            .query_one(
                "select a = date_trunc('sec', a), b, c from nested_default",
                &[],
            )
            .await
            .expect("row");
        assert!(row.get::<_, bool>(0));
        assert_eq!(row.get::<_, f64>(1), 2020.0);
        assert_eq!(row.get::<_, i32>(2), 3);
        let refused = client
            .batch_execute("create table nested_refused (a int default length(length('abc')))")
            .await
            .expect_err("length(integer)");
        let refused = refused.as_db_error().expect("a server error");
        assert_eq!(refused.code().code(), "42883");
        assert_eq!(refused.message(), "function length(integer) does not exist");
        drop(client);
        connection.await.expect("join").expect("connection");
    });
    server.stop();
}
