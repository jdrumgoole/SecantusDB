# Objects of one name in two schemas, and stored expressions (defaults, checks,
# views, index keys) that name another schema's function, sequence or type and
# keep naming it when the search path changes or it is renamed.
set search_path = nas0
create schema daj5;
create schema oth;
create function oth.fs(int) returns int language sql stable as 'select $1';
create table t0(id int primary key, n int);
create function fs(int) returns int language sql stable as 'select $1';
create index a1 on t0 (fs(n));
drop index a1;
drop function fs(int);
set search_path = nas0_daj5, nas0_public;
create table im(id int primary key, n int);
create function fs(int) returns int language sql stable as 'select $1';
create index im25 on im (fs(n));
select provolatile, prosrc, pronamespace::regnamespace from pg_proc where proname='fs' order by 1;
create function fs2(int) returns int language sql stable as 'select $1';
create index im26 on im (fs2(n));
create index im27 on im (daj5.fs2(n));
set search_path = nas0_daj5;
create index im28 on im (fs2(n));
set search_path = nas1
create schema nas1_s
set search_path = nas1_s, nas1
create function fd() returns int language sql as 'select 42'
create sequence sq
create table t2(a int default fd(), b int default fd()+1, c int default nextval('sq')+1, k int check (k > fd()))
create index on t2((k+1)) where k > 1
create view v as select fd() as x, nextval('sq') n
set search_path = nas1
insert into nas1_s.t2 default values
insert into nas1_s.t2(k) values (50)
select * from nas1_s.t2
select * from nas1_s.v
select pg_get_viewdef('nas1_s.v'::regclass)
select pg_get_constraintdef(oid) from pg_constraint where (conrelid='nas1_s.t2'::regclass) and connamespace::regnamespace::text ~ '^nas1'
select pg_get_expr(adbin, adrelid) from pg_attrdef where (select relnamespace::regnamespace::text ~ '^nas1' from pg_class where oid=adrelid) order by adrelid, adnum
alter sequence nas1_s.sq rename to sq2
insert into nas1_s.t2(k) values (50)
select pg_get_expr(adbin, adrelid) from pg_attrdef where (select relnamespace::regnamespace::text ~ '^nas1' from pg_class where oid=adrelid) order by adrelid, adnum
alter function nas1_s.fd() rename to fe
insert into nas1_s.t2(k) values (50)
select pg_get_expr(adbin, adrelid) from pg_attrdef where (select relnamespace::regnamespace::text ~ '^nas1' from pg_class where oid=adrelid) order by adrelid, adnum
select pg_get_constraintdef(oid) from pg_constraint where (conrelid='nas1_s.t2'::regclass) and connamespace::regnamespace::text ~ '^nas1'
select pg_get_viewdef('nas1_s.v'::regclass)
select * from nas1_s.v
set search_path = nas2
create sequence sq
create table t(a int default nextval('sq'), b serial)
create table u(a int default nextval('sq'))
create view v as select nextval('sq')
drop sequence sq
drop sequence t_b_seq
create schema nas2_s
create type nas2_s.en as enum ('a','b')
set search_path = nas2_s, nas2
create table t2(a int, b en default 'a'::en)
create table t3(a int, b en default 'a')
create table t4(a int, b en[] default array['a'::en])
select 'a'::en
alter table t2 alter b set default 'b'::en
insert into t2 values (1)
select * from t2
drop sequence sq cascade
select attname from pg_attrdef join pg_attribute on attrelid=adrelid and attnum=adnum where (select relnamespace::regnamespace::text ~ '^nas2' from pg_class where oid=adrelid) order by 1
set search_path = nas3
create schema nas3_s
create type nas3_s.en as enum ('a','b')
create domain nas3_s.dd as int
set search_path = nas3_s, nas3
create table t1(a int, b en, check (b <> 'b'::en))
create table t2(a int, b en check (b <> 'b'::en))
create table t3(a int, b en, c int generated always as (case when b = 'a'::en then 1 else 2 end) stored)
create table t5(a int, b en, constraint x check ((a::dd) > 1))
alter table t1 alter b set default 'b'::en
alter table t1 add column c en default 'b'::en
alter table t1 add constraint cc check (c <> 'a'::en)
alter table t1 add column d en check (d <> 'a'::en)
create index i1 on t1 ((b = 'a'::en))
create index i2 on t1 (a) where b = 'a'::en
create domain d3 as en default 'a'::en check (value <> 'b'::en)
alter domain d3 set default 'b'::en
alter domain d3 add constraint zz check (value > 'a'::en)
create function tf() returns trigger language plpgsql as 'begin return new; end'
create trigger tr before insert on t1 for each row when (new.b = 'a'::en) execute function tf()
create policy pp on t1 using (b = 'a'::en)
create rule rr as on update to t1 where old.b = 'a'::en do nothing
create statistics st on (b = 'a'::en), a from t1
create view vv as select 'a'::en x
create materialized view mm as select 'a'::en x
create table pt(a int, b en) partition by list ((b = 'a'::en))
select conname, pg_get_constraintdef(oid) from pg_constraint where (contype='c') and connamespace::regnamespace::text ~ '^nas3' order by 1
set search_path = nas3_s, nas3
create table t9(a int, b en)
create index t9_1 on t9 ((b = 'a'::en))
create index t9_2 on t9 (a) where b = 'a'::en
create index t9_3 on t9 (upper((a)::text) desc, a, (a+1))
create unique index t9_4 on t9 (a, (b::text)) include (b)
select indexrelid::regclass::text, pg_get_indexdef(indexrelid), pg_get_indexdef(indexrelid,0,true), pg_get_indexdef(indexrelid,1,true) from pg_index where indrelid = 't9'::regclass order by 1
select indexdef from pg_indexes where tablename = 't9' order by 1
create table t10 as select 'a'::en x, array['b'::en] y
select attname, atttypid::regtype from pg_attribute where attrelid = 't10'::regclass and attnum > 0 order by attnum
select * from t10
set search_path = nas3
select indexrelid::regclass::text, pg_get_indexdef(indexrelid), pg_get_indexdef(indexrelid,0,true), pg_get_indexdef(indexrelid,1,true) from pg_index where indrelid = 'nas3_s.t9'::regclass order by 1
set search_path = nas4
create schema nas4_s
create type nas4_s.en as enum ('a','b')
create domain d1 as nas4_s.en
create domain d2 as nas4_s.en default 'a'
create domain d3 as nas4_s.en default 'a'::nas4_s.en
create domain d4 as nas4_s.en check (value <> 'b'::nas4_s.en)
create domain d5 as nas4_s.en check (value <> 'b')
create domain d6 as nas4_s.en[]
set search_path = nas5
create schema nas5_a
create schema nas5_b
create table nas5_a.t(id int primary key, x int unique)
create table nas5_b.t(id int primary key, y int, x text unique)
create index ix on nas5_a.t(x) where x > 1
create index ix on nas5_b.t(y desc)
select c.relnamespace::regnamespace::text n, c.relname, pg_get_indexdef(c.oid) from pg_class c where (relkind='i' and relname ~ '^(t_|ix)') and c.relnamespace::regnamespace::text ~ '^nas5' order by 1,2
select conrelid::regclass::text, conname, pg_get_constraintdef(oid) from pg_constraint where (conname ~ '^t_') and connamespace::regnamespace::text ~ '^nas5' order by 1,2
select 'nas5_a.ix'::regclass::oid = 'nas5_b.ix'::regclass::oid, 'nas5_a.t_pkey'::regclass::text, 'nas5_b.t_pkey'::regclass::text
alter index nas5_b.ix rename to iy
select c.relnamespace::regnamespace::text n, c.relname from pg_class c where (relkind='i' and relname ~ '^(t_|i[xy])') and c.relnamespace::regnamespace::text ~ '^nas5' order by 1,2
alter index nas5_b.iy rename to ix
comment on index nas5_b.ix is 'bb'
comment on index nas5_a.ix is 'aa'
select obj_description('nas5_b.ix'::regclass), obj_description('nas5_a.ix'::regclass)
alter index nas5_b.ix set (fillfactor=50)
select c.relnamespace::regnamespace::text n, c.relname, reloptions from pg_class c where (relkind='i' and relname ~ '^(ix)') and c.relnamespace::regnamespace::text ~ '^nas5' order by 1,2
alter table nas5_b.t cluster on ix
select indrelid::regclass::text, indisclustered from pg_index where indexrelid in ('nas5_a.ix'::regclass,'nas5_b.ix'::regclass) order by 1
reindex index nas5_b.ix
drop index nas5_b.ix
select c.relnamespace::regnamespace::text n, c.relname from pg_class c where (relkind='i' and relname ~ '^(t_|i[xy])') and c.relnamespace::regnamespace::text ~ '^nas5' order by 1,2
set search_path = nas5_b, nas5_a
create index ix on t(y)
drop index ix
drop index ix
select c.relnamespace::regnamespace::text n, c.relname from pg_class c where (relkind='i' and relname ~ '^(t_|i[xy])') and c.relnamespace::regnamespace::text ~ '^nas5' order by 1,2
alter table nas5_b.t drop constraint t_x_key
alter table nas5_b.t drop constraint t_pkey
select c.relnamespace::regnamespace::text n, c.relname from pg_class c where (relkind='i' and relname ~ '^(t_|i[xy])') and c.relnamespace::regnamespace::text ~ '^nas5' order by 1,2
insert into nas5_a.t values (1,1),(1,2)
insert into nas5_b.t values (1,1),(1,2)
create type nas5_a.en as enum ('p','q')
create type nas5_b.en as enum ('q','p')
create table nas5_a.u(e nas5_a.en)
create table nas5_b.u(e nas5_b.en)
insert into nas5_a.u values ('q'),('p')
insert into nas5_b.u values ('q'),('p')
select e from nas5_a.u order by e
select e from nas5_b.u order by e
select 'p'::nas5_a.en < 'q'::nas5_a.en, 'p'::nas5_b.en < 'q'::nas5_b.en
create function nas5_a.g(int) returns int language sql as 'select 1'
create function nas5_b.g(int) returns int language sql as 'select 2'
select nas5_a.g(1), nas5_b.g(1), g(1)
create sequence nas5_a.sq start 100
create sequence nas5_b.sq start 200
select nextval('nas5_a.sq'), nextval('nas5_b.sq'), nextval('sq')
create view nas5_a.v as select 1 x
create view nas5_b.v as select 2 x
truncate nas5_a.t
drop table nas5_b.t
select count(*) from nas5_a.t
select relnamespace::regnamespace::text, relname from pg_class where relname in ('t','ix','t_pkey','t_x_key') and relnamespace::regnamespace::text ~ '^nas5' order by 1,2
set search_path = nas6
create schema nas6_a
create table nas6_a.t(id int primary key, x int unique)
create table t(id int primary key, x int unique)
select schemaname, tablename, indexname from pg_indexes where schemaname in ('nas6_a','nas6') order by 1,2,3
select pg_get_indexdef('nas6_a.t_pkey'::regclass), pg_get_indexdef('t_pkey'::regclass)
set search_path = nas7
create schema nas7_s
set search_path = nas7_s, nas7
create sequence sq
create type en as enum ('a','b')
create domain dm as int check (value > 0)
create table t(a int default nextval('sq'), b serial, c en default 'a', d en[] default '{b}', e dm default 3, f int default currval('sq')+1)
create function fd() returns int language sql as 'select 42'
create table t2(a int default fd(), b en default 'a'::en)
select attname, pg_get_expr(adbin, adrelid) from pg_attrdef join pg_attribute on attrelid=adrelid and attnum=adnum where adrelid in ('t'::regclass,'t2'::regclass) order by adrelid::regclass::text, adnum
set search_path = nas7
insert into nas7_s.t default values
insert into nas7_s.t default values
insert into nas7_s.t2 default values
select * from nas7_s.t
select * from nas7_s.t2
create sequence sq start 100
insert into nas7_s.t default values
select a, b from nas7_s.t order by b
select attname, pg_get_expr(adbin, adrelid) from pg_attrdef join pg_attribute on attrelid=adrelid and attnum=adnum where adrelid in ('nas7_s.t'::regclass,'nas7_s.t2'::regclass) order by adrelid::regclass::text, adnum
select table_name, column_name, column_default, data_type, udt_schema, udt_name, domain_name from information_schema.columns where table_schema='nas7_s' order by 1, ordinal_position
alter sequence nas7_s.sq rename to sq2
insert into nas7_s.t default values
select attname, pg_get_expr(adbin, adrelid) from pg_attrdef join pg_attribute on attrelid=adrelid and attnum=adnum where adrelid = 'nas7_s.t'::regclass order by adnum
drop sequence nas7_s.sq2
select format_type('nas7_s.en'::regtype, null), format_type('nas7_s.dm'::regtype, null), 'nas7_s.en'::regtype, 'nas7_s.en[]'::regtype
select 'a'::nas7_s.en, pg_typeof('a'::nas7_s.en), pg_typeof('{a}'::nas7_s.en[])
set search_path = nas7_s
select pg_typeof('a'::nas7_s.en), 'nas7_s.t'::regclass, 'nas7_s.sq2'::regclass
create view v as select a, c, fd() as x from t where c = 'a'
select pg_get_viewdef('v'::regclass)
set search_path = nas7
select pg_get_viewdef('nas7_s.v'::regclass)
select * from nas7_s.v
alter table nas7_s.t2 add constraint ck check (b = 'a'::nas7_s.en and a = nas7_s.fd())
select conname, pg_get_constraintdef(oid) from pg_constraint where (conname = 'ck') and connamespace::regnamespace::text ~ '^nas7'
create table nas7_s.r(id int primary key, x int references nas7_s.t2)
create table nas7_s.p(id int primary key)
create table q(id int primary key, pid int references nas7_s.p)
select conname, pg_get_constraintdef(oid) from pg_constraint where (contype='f') and connamespace::regnamespace::text ~ '^nas7' order by 1
set search_path = nas7_s
select conname, pg_get_constraintdef(oid) from pg_constraint where (contype='f' or conname='ck') and connamespace::regnamespace::text ~ '^nas7' order by 1
alter sequence nas7_s.sq2 set schema nas7
select attname, pg_get_expr(adbin, adrelid) from pg_attrdef join pg_attribute on attrelid=adrelid and attnum=adnum where adrelid = 'nas7_s.t'::regclass order by adnum
insert into nas7_s.t default values
set search_path = nas8
create schema nas8_s
create type nas8_s.en as enum ('a','b')
create type nas8_s.co as (a int)
create domain nas8_s.dm as int
create type en2 as enum ('a','b')
create table t(a nas8_s.en[], b nas8_s.co[], c nas8_s.dm[], d en2[], e nas8_s.en, f nas8_s.co, g nas8_s.dm)
insert into t values ('{a}', array[row(1)::nas8_s.co], '{1}', '{b}','a',row(2),3)
select * from t
select a, b, c from t
select a from t group by a
select a[1], b[1], c[1] from t
select '{a}'::nas8_s.en[], array['a'::nas8_s.en], array_agg(e) from t
select pg_typeof(a), pg_typeof(b), pg_typeof(c), pg_typeof(array_agg(e)) from t group by a,b,c
create type a_en as enum ('z')
create schema nas8_q
create type nas8_q.en as enum ('x','y')
create type nas8_q.en2 as enum ('x','y')
create table t9(e en2, x nas8_q.en2, y nas8_q.en, z nas8_s.en)
insert into t9 values ('a','x','y','b')
select * from t9
insert into t9(y) values ('a')
insert into t9(e) values ('x')
select t.typname, n.nspname, e.enumlabel from pg_enum e join pg_type t on t.oid=enumtypid join pg_namespace n on n.oid=typnamespace where nspname ~ '^nas8' order by 2,1,3
select t.typname, a.typname from pg_type t join pg_type a on a.oid=t.typarray where t.typtype='e' and t.typnamespace::regnamespace::text ~ '^nas8' order by 1,2
drop type nas8_q.en2
drop type nas8_q.en2 cascade
select * from t9
alter type nas8_q.en rename to en3
alter type nas8_q.en3 add value 'zz'
insert into t9(y) values ('zz')
select max(y), min(y) from t9
alter type nas8_q.en3 set schema nas8
select * from t9
select enum_range(null::en3), enum_last(null::nas8_s.en)
# Leave nothing for the next corpus's catalogue reads to find.
set search_path = public
set client_min_messages = warning
drop schema if exists nas0 cascade
drop schema if exists nas1_s cascade
drop schema if exists nas1 cascade
drop schema if exists nas2_s cascade
drop schema if exists nas2 cascade
drop schema if exists nas3_s cascade
drop schema if exists nas3 cascade
drop schema if exists nas4_s cascade
drop schema if exists nas4 cascade
drop schema if exists nas5_a cascade
drop schema if exists nas5_b cascade
drop schema if exists nas5 cascade
drop schema if exists nas6_a cascade
drop schema if exists nas6 cascade
drop schema if exists nas7_s cascade
drop schema if exists nas7 cascade
drop schema if exists nas8_q cascade
drop schema if exists nas8_s cascade
drop schema if exists nas8 cascade
