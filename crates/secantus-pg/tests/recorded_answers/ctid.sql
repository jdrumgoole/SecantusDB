-- ctid as an output column, through subqueries and joins.
create table t (id int, a int);
insert into t values (1,1),(2,2),(3,3);
select ctid from t;
--: ctid tid
--| (0,1)
--| (0,2)
--| (0,3)
select q.ctid from (select ctid from t) q order by 1;
--: ctid tid
--| (0,1)
--| (0,2)
--| (0,3)
select c from (select ctid as c, id from t) q where id = 2;
--: c tid
--| (0,2)
select ctid, id from (select ctid, * from t) q order by id;
--: ctid tid, id int4
--| (0,1) | 1
--| (0,2) | 2
--| (0,3) | 3
select x.ctid from (select ctid, a from t where a > 1) x join t on t.ctid = x.ctid order by 1;
--: ctid tid
--| (0,2)
--| (0,3)
select id from (select tableoid::regclass::text as r, id from t) q order by id;
--: id int4
--| 1
--| 2
--| 3
select x from (select xmin is not null as x from t) q;
--: x bool
--| t
--| t
--| t
select q.id from (select id, ctid c from t limit 2) q;
--: id int4
--| 1
--| 2
with q as (select ctid from t) select * from q;
--: ctid tid
--| (0,1)
--| (0,2)
--| (0,3)
with q as materialized (select ctid from t) select ctid from q;
--: ctid tid
--| (0,1)
--| (0,2)
--| (0,3)
with q as (select ctid, id from t) select ctid, id from q where id > 1;
--: ctid tid, id int4
--| (0,2) | 2
--| (0,3) | 3
delete from t where ctid in (select ctid from t where id = 1);
delete from t where ctid = any(array(select ctid from t where id = 2 limit 1));
with q as (select ctid as rid from t limit 1) delete from t using q where q.rid = t.ctid returning t.*;
--: id int4, a int4
--| 3 | 3
select * from (select ctid from t union all select ctid from t) q;
--: ctid tid
create view vc as select ctid, id from t;
select ctid from vc;
--: ctid tid
select id from vc;
--: id int4
select ctid from (select id from t) q;
--! 42703 column "ctid" does not exist
select q.ctid from (select id from t) q;
--! 42703 column q.ctid does not exist
select tableoid::regclass, q.id from (select tableoid, id from t) q;
--: tableoid regclass, id int4
drop table if exists t cascade;
select tz from t4 order by 1 limit 1 select tz from t4 order by 1 select tz from t4 order by tz limit 1 select * from (select tz from t4 order by tz limit 1) q select (select tz from t4 order by tz desc limit 1) select (select tz from t4 order by tz) select (select tz from t4 order by id limit 1) select (select tz from t4 order by tz, id limit 1) select array(select tz from t4 order by tz) select (select ts from t4 order by ts limit 1) select (select id from t4 order by tz limit 1) select id from t4 order by tz limit 1 select (select d from t2 order by d limit 1) select distinct on (b) b, a as k, f as a from t2 order by b, k select distinct on (b) b, a as k, f as a from t2 order by b, a select distinct on (b) b, a as k, f as a from t2 order by b, t2.a select m from t3 union select m from t3 order by 1 select m from t3 union select m from t3 order by 1 desc limit 1 select m from t3 except select 'sad'::mood order by 1;
--! 42601 syntax error at or near "select"
