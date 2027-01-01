-- Dates, times and intervals in a session outside UTC; a volatile CTE read twice.
create table t (id int primary key, a int);
insert into t select g, g from generate_series(1,3) g;
create table dd (id int, d date, ts timestamp, tz timestamptz);
insert into dd values (1,'2024-03-10','2024-03-10','2024-03-10 00:00'),(2,'2024-07-01','2024-07-01 12:00','2024-07-01 12:00');
set timezone='America/New_York';
with c as (select id, random() r from t), u as (update t set a = a from c where c.id = t.id returning t.id, c.r) select count(*) from u join c using (id) where u.r = c.r;
--: count int8
--| 3
create sequence s1;
with c as (select nextval('s1') n from generate_series(1,2)), u as (update t set a = a from c where c.n = t.id returning t.id, c.n) select (select count(*) from u), (select max(n) from c);
--: count int8, max int8
--| 2 | 2
select last_value from s1;
--: last_value int8
--| 2
with recursive c as (select nextval('s1') n from generate_series(1,2)), r as (select 1 i union all select i+1 from r where i < 3), u as (update t set a = a from c where c.n = t.id returning t.id, c.n) select (select count(*) from u), (select max(n) from c), (select count(*) from r);
--: count int8, max int8, count int8
--| 1 | 4 | 3
select last_value from s1;
--: last_value int8
--| 4
select id, d < (d + interval '0') x, d < (d + interval '1 hour') y, d = (d + interval '0') z from dd order by id;
--: id int4, x bool, y bool, z bool
--| 1 | f | t | t
--| 2 | f | t | t
select id, (d + interval '0') > d x, d <= ts, ts < tz, d < tz, d = tz from dd order by id;
--: id int4, x bool, ?column? bool, ?column? bool, ?column? bool, ?column? bool
--| 1 | f | t | f | f | f
--| 2 | f | t | f | t | f
select id from dd where d < (d + interval '0') order by id;
--: id int4
select id, tz in (select d::timestamp from dd) x, tz in (select ts from dd) y, tz = any(select ts from dd) z, ts in (select tz from dd), d in (select tz from dd), tz in (select d from dd) from dd order by id;
--: id int4, x bool, y bool, z bool, ?column? bool, ?column? bool, ?column? bool
--| 1 | f | f | f | f | f | f
--| 2 | f | f | f | f | f | f
select id from dd where tz in (select ts from dd) order by id;
--: id int4
select interval '1 second' / 7, interval '1 day' / 7, interval '3 us'/2, interval '5 us'/2, interval '1 us'/2, interval '7 us' * 0.5, interval '1 mon'/7, interval '-3 us'/2, interval '1 mon 1 day 1 us' / 3;
--: ?column? interval, ?column? interval, ?column? interval, ?column? interval, ?column? interval, ?column? interval, ?column? interval, ?column? interval, ?column? interval
--| 00:00:00.142857 | 03:25:42.857143 | 00:00:00.000002 | 00:00:00.000002 | 00:00:00 | 00:00:00.000004 | 4 days 06:51:25.6896 | -00:00:00.000002 | 10 days 08:00:00
select q.ctid from (select ctid from t) q order by 1;
--: ctid tid
--| (0,7)
--| (0,8)
--| (0,9)
select c from (select ctid as c, id from t) q where id = 2;
--: c tid
--| (0,8)
select ctid, id from (select ctid, * from t) q order by id;
--: ctid tid, id int4
--| (0,7) | 1
--| (0,8) | 2
--| (0,9) | 3
select x.ctid from (select ctid, a from t where a > 1) x join t on t.ctid = x.ctid order by 1;
--: ctid tid
--| (0,8)
--| (0,9)
select id, a, count(*) from (values (1,1),(1,null),(null,2),(null,null)) v(id,a) group by rollup(id,a);
--: id int4, a int4, count int8
--| ~ | ~ | 4
--| ~ | ~ | 1
--| 1 | 1 | 1
--| 1 | ~ | 1
--| ~ | 2 | 1
--| ~ | ~ | 2
--| 1 | ~ | 2
select a, count(*) from (values (1),(null),(2)) v(a) group by rollup(a);
--: a int4, count int8
--| ~ | 3
--| ~ | 1
--| 1 | 1
--| 2 | 1
select id, a, count(*) from (values (1,1),(1,null),(null,2),(null,null)) v(id,a) group by rollup(id,a) order by id, a;
--: id int4, a int4, count int8
--| 1 | 1 | 1
--| 1 | ~ | 1
--| 1 | ~ | 2
--| ~ | 2 | 1
--| ~ | ~ | 1
--| ~ | ~ | 2
--| ~ | ~ | 4
select id, a, grouping(id,a), count(*) from (values (2,1),(1,null),(null,2),(null,null)) v(id,a) group by cube(id,a);
--: id int4, a int4, grouping int4, count int8
--| ~ | ~ | 3 | 4
--| ~ | ~ | 0 | 1
--| 2 | 1 | 0 | 1
--| 1 | ~ | 0 | 1
--| ~ | 2 | 0 | 1
--| ~ | ~ | 1 | 2
--| 1 | ~ | 1 | 1
--| 2 | ~ | 1 | 1
--| ~ | ~ | 2 | 2
--| ~ | 1 | 2 | 1
--| ~ | 2 | 2 | 1
create table p (id int, a int) partition by range (id);
create table p1 partition of p for values from (0) to (10);
create index p_a on p (a);
create unique index on p (id);
select tablename, indexname, indexdef from pg_indexes where schemaname='public' order by 1,2;
--: tablename name, indexname name, indexdef text
--| p | p_a | CREATE INDEX p_a ON ONLY public.p USING btree (a)
--| p | p_id_idx | CREATE UNIQUE INDEX p_id_idx ON ONLY public.p USING btree (id)
--| p1 | p1_a_idx | CREATE INDEX p1_a_idx ON public.p1 USING btree (a)
--| p1 | p1_id_idx | CREATE UNIQUE INDEX p1_id_idx ON public.p1 USING btree (id)
--| t | t_pkey | CREATE UNIQUE INDEX t_pkey ON public.t USING btree (id)
create table di (id int, constraint di_u unique (id) deferrable initially immediate);
insert into di values (1),(2),(3);
update di set id = id + 1;
select * from di order by 1;
--: id int4
--| 2
--| 3
--| 4
insert into di values (3);
--! 23505 duplicate key value violates unique constraint "di_u"
begin;
insert into di values (2);
--! 23505 duplicate key value violates unique constraint "di_u"
rollback;
begin;
set constraints all deferred;
insert into di values (2);
delete from di where id = 2;
commit;
select * from di order by 1;
--: id int4
--| 3
--| 4
begin;
set constraints di_u deferred;
insert into di values (3);
set constraints di_u immediate;
--! 23505 duplicate key value violates unique constraint "di_u"
rollback;
begin;
set constraints di_u deferred;
insert into di values (3);
commit;
--! 23505 duplicate key value violates unique constraint "di_u"
insert into di values (3) on conflict do nothing;
--! 55000 ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters
insert into di values (3) on conflict (id) do nothing;
--! 55000 ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters
select * from di order by 1;
--: id int4
--| 3
--| 4
create table di2 (id int primary key deferrable initially immediate, b int);
insert into di2 values (1,1),(2,2),(3,3);
update di2 set id = id + 1;
update di2 set id = 3;
--! 23505 duplicate key value violates unique constraint "di2_pkey"
update di2 set id = 4 - id + 1;
select * from di2 order by 1;
--: id int4, b int4
--| 1 | 3
--| 2 | 2
--| 3 | 1
create table rf (x int references di2 (id));
--! 55000 cannot use a deferrable unique constraint for referenced table "di2"
create sequence s2;
create table sd (id int default nextval('s2'), b serial);
drop sequence s2;
--! 2BP01 cannot drop sequence s2 because other objects depend on it
drop sequence sd_b_seq;
--! 2BP01 cannot drop sequence sd_b_seq because other objects depend on it
drop sequence s2 cascade;
create sequence s3;
drop sequence s3;
create table sq (id serial, b int);
alter table sq drop column id;
select relname from pg_class where relname like 'sq%' order by 1;
--: relname name
--| sq
--| sql_features
--| sql_implementation_info
--| sql_parts
--| sql_sizing
create table sq2 (id int generated always as identity, b int);
alter table sq2 drop column id;
select relname from pg_class where relname like 'sq2%' order by 1;
--: relname name
--| sq2
create table sq3 (id int);
create sequence own1 owned by sq3.id;
drop sequence own1;
create sequence own2 owned by sq3.id;
alter table sq3 drop column id;
select relname from pg_class where relname like 'own%' order by 1;
--: relname name
