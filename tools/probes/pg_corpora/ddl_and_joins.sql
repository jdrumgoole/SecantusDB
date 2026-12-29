# Identity and generated columns added to a table with rows, keys that
# reference their own table, index definitions and what may be in them, and
# function scans joined to tables.
SET search_path = daj, public
create schema rs
create table rt(id serial primary key, a text, b int, "Mixed Case" int, c jsonb, constraint uq unique(a,b))
create index i2 on rt(b,lower(a) desc)
create index i6 on rt((b+1),(c->>'x'))
create index i8 on rt("Mixed Case" nulls first)
create index i9 on rt((a||'x') collate "C", b desc, id desc nulls last)
create index i10 on rt using hash(b)
create table rs.q(id int primary key, r int references rs.rt(id))
select indexrelid::regclass::text, indkey, indoption, indclass from pg_index where indexrelid::regclass::text like 'i%' order by 1
select indexrelid::regclass::text, generate_subscripts(indkey,1), unnest(indkey), unnest(indoption) from pg_index where indexrelid::regclass::text like 'i%' order by 1,2
select array_lower(indkey,1), array_upper(indkey,1), indkey[0], indkey[1], array_length(indkey,1), array_ndims(indkey), cardinality(indkey::int2[]) from pg_index where indexrelid='i2'::regclass
select array_lower(indclass,1), indclass[0]=indclass[1], indcollation[0], indcollation[1] from pg_index where indexrelid='i2'::regclass
select '1 2 3'::int2vector, ('1 2 3'::int2vector)[0], array_lower('1 2 3'::int2vector,1), '1 2'::int2vector::int2[], array_lower('1 2'::oidvector::oid[],1)
select s, pg_get_indexdef('i2'::regclass, s, true), pg_get_indexdef('i6'::regclass, s, true), pg_get_indexdef('i6'::regclass, s, false), pg_get_indexdef('i9'::regclass, s, true), pg_get_indexdef('i8'::regclass, s, true) from generate_series(0,4) s
select pg_get_indexdef('i6'::regclass)
select pg_get_indexdef('i6'::regclass,0,true)
select pg_get_indexdef('i9'::regclass)
select conname, conrelid::regclass::text, confrelid::regclass::text, conkey, confkey, conindid::regclass::text, pg_get_constraintdef(oid,true) from pg_constraint where contype='f' order by 1,2
set search_path to rs
select conname, conrelid::regclass::text, confrelid::regclass::text, pg_get_constraintdef(oid,true) from pg_constraint where contype='f' order by 1,2
SET search_path = public
SET search_path = daj1, public
create schema rs
create type mood as enum('a','b')
create domain dt as text check (value<>'')
create table t(id int primary key, a text, v varchar(9), n numeric, m mood, ia int[], d dt, j jsonb, ts timestamptz, bp char(5), "Q ""x" text, r int4range, n2 name collate "C")
create index k1 on t(lower(a) text_pattern_ops desc nulls last)
create index k2 on t(m desc, ia, d nulls first)
create index k3 on t using gin (j jsonb_path_ops)
create index k4 on t using gin ((j->'a'))
create index k5 on t using gin (to_tsvector('english', a))
create index k6 on t using hash (lower(v))
create index k7 on t(("Q ""x" || ', DESC'), n2)
create index k8 on t(coalesce(a, 'x ) y'), (n*2) desc) include (v, ts) where n>1 and a is not null
create index k9 on t using brin (ts, (id+1))
create index k10 on t using gist (r)
create index k11 on t(v varchar_pattern_ops, bp)
create index k12 on t((lower(a) collate "C"), upper(v) collate "POSIX")
create index k13 on t((a collate "C"))
create index k14 on t((id::text), (id::text) collate "C", ((j->>'k')::int) desc)
create index k15 on t((case when id>1 then a end))
create index k16 on t((m::text))
create index k17 on t((id+1) collate "C")
create index k18 on t((id+1) text_ops)
create index k19 on t(lower(a) collate "nope")
create index k20 on t(lower(a) nope_ops)
select indexrelid::regclass::text, indnatts, indnkeyatts, indkey, indoption, indclass::text, indcollation::text from pg_index where indexrelid::regclass::text ~ '^k' and indexrelid::regclass::text not in ('k2') order by 1
select i.indexrelid::regclass::text, s, (select opcname from pg_opclass where oid=indclass[s]), (select collname from pg_collation where oid=indcollation[s]) from pg_index i, generate_series(0,2) s where indexrelid::regclass::text ~ '^k' and s<indnkeyatts order by 1,2
select indexrelid::regclass::text, pg_get_indexdef(indexrelid) from pg_index where indexrelid::regclass::text ~ '^k' order by 1
select indexrelid::regclass::text, pg_get_indexdef(indexrelid,0,true) from pg_index where indexrelid::regclass::text ~ '^k' order by 1
select indexrelid::regclass::text, s, pg_get_indexdef(indexrelid,s,true), pg_get_indexdef(indexrelid,s,false) from pg_index, generate_series(1,4) s where indexrelid::regclass::text ~ '^k' order by 1,2
select indexrelid::regclass::text, pg_get_expr(indpred,indrelid), pg_get_expr(indpred,indrelid,true), pg_get_expr(indexprs,indrelid) from pg_index where indexrelid::regclass::text ~ '^k' order by 1
insert into t(id,a) values(1,'b'),(2,'A'),(3,'a'),(4,'B'),(5,'é')
select id from t order by lower(a) collate "C", id
select id from t where lower(a) like 'a%' order by id
select id from t where lower(a)='b' order by id
create table rs.t(id int primary key, r int references t(id), s int references rs.t(id))
select conname, confrelid::regclass::text from pg_constraint where contype='f' order by 1
set search_path to rs, public
create table u(id int primary key, r int references u(id), q int references t(id))
select conname, conrelid::regclass::text, confrelid::regclass::text from pg_constraint where contype='f' order by 1,2
reset search_path
create temp table t(id int primary key, r int references t(id))
select conname, confrelid::regclass::text from pg_constraint where contype='f' order by 1,2
create table u2(id int primary key, foreign key (id) references u2(id))
create table rs.w(id int primary key, r int references w(id))
create table w(id int primary key, r int references w(id))
create table rs.w(id int primary key, r int references w(id))
alter table rs.w add constraint z foreign key (r) references w(id)
select conname, conrelid::regclass::text, confrelid::regclass::text from pg_constraint where contype='f' order by 1,2
SET search_path = public
SET search_path = daj2, public
create table p(id int primary key, ts timestamp, tz timestamptz, t time)
create table c(id int primary key, pid int, ts timestamp)
insert into p values (1,'2020-01-01','2020-01-01','01:00'),(2,'2020-01-02','2020-01-02','02:00')
insert into c values (1,1,'2020-01-01'),(2,2,'2020-01-02')
select count(*) from p join c on p.id=c.pid where p.ts > '2019-01-01'
select count(*) from p join c on p.id=c.pid where p.tz > '2019-01-01'
select count(*) from p join c on p.id=c.pid where p.t = '01:00'
select count(*) from p join c on p.id=c.pid where p.ts in ('2020-01-01','2020-01-02')
select count(*) from p left join c on p.id=c.pid and p.ts = '2020-01-01'
select p.id from p join c on p.id=c.pid where p.ts between '2019-01-01' and '2021-01-01'
select p.id from p join c on p.id=c.pid where p.ts > '2019-01-01' order by 1
select p.ts, c.ts from p join c on p.id=c.pid where p.ts > '2019-01-01' order by 1
create table x(a int)
insert into x values (3),(4)
alter table x add column id int generated always as identity
alter table x add column g int generated always as (a*2) stored
alter table x add column d int generated by default as identity (start 10 increment 5)
select * from x order by a
insert into x(a) values(5) returning *
create table a(pid int primary key, n text)
create table b(id int primary key, pid int)
select a.n from a join b on nosuch.pid=b.pid
select a.n from a join b on a.pid=b.pid where nosuch.pid=1
select a.n from a, b where nosuch.pid=1
select a.n from a join b on a.pid=b.pid group by nosuch.n
select a.n from a join b on a.pid=b.pid order by nosuch.n
begin
create sequence s1
values (nextval('s1'))
create table sq(id serial, a text)
insert into sq values (nextval('sq_id_seq'),'a'),(nextval('sq_id_seq'),'b')
select * from sq
values (currval('s1'), setval('s1',9))
commit
select * from current_date where false
select count(*) from now()
select * from lower('A')
select * from abs(-1) as t(x)
select * from coalesce(1,2)
select * from lower('A') with ordinality
select x.* from upper('b') x, lower('C') y
select count(*) from current_user
create table i(id int primary key, u text unique, p text references i(u))
create table i2(a int, b int, c int, d int, unique(a,b), foreign key(c,d) references i2(a,b))
create table n(name varchar(50) primary key, parent varchar(50) references n(name) on update cascade)
insert into n values ('n1',null)
insert into n values ('n2','n1'),('n3','n1')
update n set name='new n1' where name='n1'
select * from n order by 1
create table q1(id int, jb jsonb, k text)
create index qx on q1 (id) include (k)
create unique index qn on q1 (k) nulls not distinct
create index qj on q1 using gin ((jb->'x') jsonb_path_ops)
select attrelid::regclass::text, attname, attnum from pg_attribute where attrelid in ('qx'::regclass,'qn'::regclass,'qj'::regclass) order by 1,3
select indexrelid::regclass::text, indnullsnotdistinct from pg_index where indrelid='q1'::regclass order by 1
select pg_get_indexdef('qj'::regclass), pg_get_indexdef('qn'::regclass)
create table u2(id int, y int)
insert into u2 values (1,20)
select * from (select id, null as y from u2 union select id, y from u2) q order by id, y
select * from (select id, null as y from u2 union all select id, y from u2) q order by id, y
select pg_typeof(y) from (select id, null as y from u2 union all select id, y from u2) q
SET search_path = public
SET search_path = daj3, public
create table s1 (id int primary key, parent int references s1 on update cascade)
insert into s1 values (1,null),(2,1),(3,3)
update s1 set id=10 where id=1
select * from s1 order by id
update s1 set id=30 where id=3
select * from s1 order by id
update s1 set id=id+100
select * from s1 order by id
create table s2 (id int primary key, parent int references s2 on update set null)
insert into s2 values (1,1),(2,1),(3,2)
update s2 set id=id+10
select * from s2 order by id
create table s3 (id int primary key, parent int references s3 on update cascade)
insert into s3 values (3,null),(2,3),(1,2)
update s3 set id=id+1
select * from s3 order by id
create table s4 (id int primary key, u int unique, parent int references s4(u) on update cascade)
insert into s4 values (1,1,1),(2,2,1)
update s4 set u=u+10
select * from s4 order by id
update s4 set u=99, parent=11 where id=1
select * from s4 order by id
create table s5 (id int primary key, parent int references s5)
insert into s5 values (1,1),(2,1)
update s5 set id=9 where id=1
update s5 set id=id+10
update s5 set id=9, parent=9 where id=2
select * from s5 order by id
create table s6 (id int primary key, parent int default 7 references s6 on update set default)
insert into s6 values (7,null),(1,1),(2,1)
update s6 set id=11 where id=1
select * from s6 order by id
SET search_path = public
SET search_path = daj4, public
create table p (id int primary key, ts timestamp, tm time, k int)
create table c (id int primary key, pid int)
insert into p values (1,'2020-01-01 10:00','10:00',1),(2,'2020-02-01 10:00:00.123456','11:00',2),(3,'2018-01-01','12:00',3)
insert into c values (1,1),(2,2),(3,3)
select count(*) from p join c on p.id=c.pid where p.ts > '2019-01-01'
select count(*) from p join c on p.id=c.pid where p.ts > '2019-01-01'::timestamp
select count(*) from p join c on p.id=c.pid where p.ts > timestamp '2019-01-01'
select p.ts from p join c on p.id=c.pid where p.ts > '2019-01-01'
select p.ts from p join c on p.id=c.pid order by p.ts
select p.ts > '2019-01-01' from p join c on p.id=c.pid order by p.id
select count(*) from p join c on p.id=c.pid where (p.ts > '2019-01-01') is true
select count(*) from p, c where p.ts > '2019-01-01'
select count(*) from p left join c on p.id=c.pid where p.ts > '2019-01-01'
select count(*) from p join c on p.id=c.pid where p.ts > '2019-01-01' and c.id < 10
select count(*) from p join c on p.id=c.pid and p.ts > '2019-01-01'
select p.id from p join c on p.id=c.pid where p.ts > '2019-01-01' order by 1
select count(*) from p join c on p.id=c.pid where p.ts is not null
select count(*) from p join c on p.id=c.pid where p.ts = '2020-01-01 10:00'
select count(*) from p join c on p.id=c.pid where p.ts = '2020-02-01 10:00:00.123456'
select count(*) from p join c on p.id=c.pid where p.tm = '10:00'
select count(*) from p join c on p.id=c.pid where p.tm > '10:30'
select count(*) from p join c on p.id=c.pid where p.tm = '10:00:00'
SET search_path = public
SET search_path = daj5, public
create type mood as enum('a','b')
create table im(id int primary key, a text, m mood, ts timestamp, tz timestamptz, n int, j jsonb, d date)
create index im1 on im ((m::text))
create index im2 on im ((tz::date))
create index im3 on im ((ts::date))
create index im4 on im (date_trunc('day', tz))
create index im5 on im (date_trunc('day', ts))
create index im6 on im ((a || n))
create index im7 on im ((a || 'x'))
create index im8 on im ((n::text))
create index im9 on im ((a::date))
create index im10 on im (lower(a)) where tz > now()
create index im11 on im (a) where tz > '2020-01-01'
create index im12 on im (concat(a, n))
create index im13 on im ((extract(year from tz)))
create index im14 on im ((extract(year from tz at time zone 'UTC')))
create index im15 on im ((tz + interval '1 day'))
create index im16 on im ((j->>'x'))
create index im17 on im (((j->>'x')::int))
create index im18 on im (((j->>'x')::timestamptz))
create index im19 on im (to_tsvector('english', a))
create index im20 on im (to_tsvector(a))
create index im21 on im ((coalesce(a, 'z')))
create index im22 on im ((n + 1), (a collate "C"))
create index im23 on im ((d + 1)) where d is not null and a <> 'q'
create unique index im24 on im (a, n) include (d) nulls not distinct
create function fs(int) returns int language sql stable as 'select $1'
create function fi(int) returns int language sql immutable as 'select $1'
create index im25 on im (fs(n))
create index im26 on im (fi(n))
create table g1(a int, b timestamptz, c date generated always as (b::date) stored)
create table g2(a int, b text, c text generated always as (b || a) stored)
create table g3(a int, b text, c text generated always as (b || 'x') stored)
alter table g3 add column d text generated always as (now()::text) stored
alter table g3 add column d int generated always as (a * 2) stored
select indexname, indexdef from pg_indexes where tablename='im' order by 1
select i.indexrelid::regclass, indnatts, indnkeyatts, indnullsnotdistinct, pg_get_expr(indexprs,indrelid), pg_get_expr(indpred,indrelid) from pg_index i where indrelid='im'::regclass order by i.indexrelid::regclass::text
select c.relname, a.attnum, a.attname, a.atttypid::regtype from pg_attribute a join pg_class c on c.oid=a.attrelid where c.relname ~ '^im' and c.relkind='i' order by 1,2
select a.indexrelid::regclass, (select array_agg((select attname from pg_attribute x where x.attrelid=a.indrelid and x.attnum=a.indkey[s])) from generate_subscripts(a.indkey,1) s) from pg_index a where indrelid='im'::regclass order by a.indexrelid::regclass::text
begin
create sequence sq1
select nextval('sq1')
create table sqt(v bigint)
insert into sqt values (nextval('sq1'))
insert into sqt select nextval('sq1')
values (nextval('sq1'))
values (currval('sq1')), (setval('sq1', 20))
alter sequence sq1 rename to sq2
insert into sqt values (nextval('sq2'))
insert into sqt values (nextval('sq2')) returning v
select * from sqt order by 1
create table ser(id serial, x int)
insert into ser(x) values (1),(2) returning id
values (nextval('ser_id_seq'), lastval())
commit
select null as x from im union all select 1 order by 1
select null as x from (values (1)) v union select 2 order by 1
select a, null as n from (values (1)) v(a) union all select 2, 3 order by 1
select a, 'q' as n from (values (1)) v(a) union all select 2, 'z' order by 1
select null, a from (values (1)) v(a) union select 2, null order by 2
create table zz(a int)
select * from im
drop schema if exists public
create table zz(a int primary key, b text unique)
insert into zz values (1,'x') returning *
select current_schema(), 'zz'::regclass
create schema if not exists public
select count(*) from pg_class where relname like 'zz%'
SET search_path = public
# Leave nothing for the next corpus's catalogue reads to find.
set search_path = public
set client_min_messages = warning
drop schema if exists daj cascade
drop schema if exists daj1 cascade
drop schema if exists daj2 cascade
drop schema if exists daj3 cascade
drop schema if exists daj4 cascade
drop schema if exists daj5 cascade
drop schema if exists rs cascade
