# A date, time or interval read from a subquery, a join, a CTE, a view, a
# set operation: filtered, compared and printed with its microseconds.
SET search_path = ddt, public
create table p(id int primary key, ts timestamp, tz timestamptz, tm time, tt timetz, d date, iv interval, g int)
create table c(id int primary key, pid int, ts timestamp)
insert into p values (1,'2020-01-01 10:00','2020-01-01 10:00+00','10:00','10:00+01','2020-01-01','1 day',1),(2,'2020-02-01 10:00:00.123456','2020-02-01 10:00:00.123456+00','11:00:00.5','11:00+02','2020-02-01','2 hours',1),(3,'2020-02-01 10:00:00.123457','2020-02-01 10:00:00.123457+00','12:00','12:00+00','2020-02-02','3 min',2),(4,null,null,null,null,null,null,2),(5,'infinity','-infinity','24:00','00:00+00','infinity','0',3)
insert into c select id, id, ts from p
select id from (select id, ts from p) x where ts > '2019-01-01' order by 1
select id from (select id, ts from p offset 0) x where ts = '2020-02-01 10:00:00.123456' order by 1
select id from (select id, ts from p offset 0) x where ts > '2020-02-01 10:00:00.123456' order by 1
select id from (select id, ts from p offset 0) x where ts between '2020-01-01' and '2020-02-01 10:00:00.123456' order by 1
select id, ts from (select id, ts from p offset 0) x where ts < '2020-02-01 10:00:00.123457' order by 1
select id, tz from (select id, tz from p offset 0) x where tz < '2020-02-01 10:00:00.123457+00' order by 1
select id from (select id, tm from p offset 0) x where tm = '10:00'
select id from (select id, tm from p offset 0) x where tm >= '11:00:00.5' order by 1
select id from (select id, tt from p offset 0) x where tt = '10:00+01'
select id from (select id, tt from p offset 0) x where tt < '10:00+00' order by 1
select id from (select id, iv from p offset 0) x where iv = '24 hours'
select id from (select id, d from p offset 0) x where d = '2020-02-01'
select p.id from p join c on p.id=c.pid where p.tm = '10:00'
select p.id from p join c on p.id=c.pid where p.tt = '10:00+01'
select p.id from p join c on p.id=c.pid where p.iv = '24 hours'
select p.id from p join c on p.id=c.pid where p.tz = '2020-01-01 10:00+00'
select p.id from p join c on p.id=c.pid where p.tz = '2020-01-01 12:00+02'
select a.id, b.id from p a join p b on a.ts = b.ts order by 1,2
select a.id, b.id from p a join p b on a.ts < b.ts order by 1,2
select a.id, b.id from p a join c b using (ts) order by 1,2
select ts, count(*) from p group by ts order by 1
select ts, count(*) from (select ts from p union all select ts from c) x group by ts order by 1
select ts from p union select ts from c order by 1
select ts from p intersect select ts from c where id<3 order by 1
select ts from p except select ts from c where id<3 order by 1
select distinct ts from (select ts from p union all select ts from c) x order by 1
select max(ts), min(ts), max(tz), min(tz), max(tm), min(tm), max(iv), min(d) from p where id<4
select max(ts), min(ts), max(tz), min(tz) from (select * from p where id<4) x
select g, max(ts), min(tz) from p where id<4 group by g order by g
select array_agg(ts order by ts) from p where id<4
select array_agg(ts order by ts desc) from (select ts from p where id<4) x
select id, lag(ts) over (order by ts), ts - lag(ts) over (order by ts) from p where id<4 order by id
select id, rank() over (order by ts desc) from (select id, ts from p where id<4) x order by id
select id, first_value(tz) over (partition by g order by id) from p where id<4 order by id
with w as (select id, ts, tz from p) select id, ts, tz from w where ts >= '2020-02-01 10:00:00.123457' order by 1
with w as materialized (select id, ts, tz from p) select w.id, w.ts from w join c on w.id=c.pid where w.ts >= '2020-02-01 10:00:00.123457' order by 1
with recursive r(n, t) as (select 1, timestamp '2020-01-01 00:00:00.000001' union all select n+1, t + interval '1 microsecond' from r where n<4) select * from r where t > '2020-01-01 00:00:00.000002'
create view pv as select id, ts, tz, tm from p
select id, ts from pv where ts = '2020-02-01 10:00:00.123457'
select v.id, v.tz from pv v join c on c.id=v.id where v.tz > '2020-02-01 10:00:00.123456+00' order by 1
create materialized view pm as select id, ts, tz, tm from p
select id, ts, tz from pm where ts > '2020-02-01 10:00:00.123456' order by 1
create table p2 as select id, ts, tz, tm from (select * from p) x
select id, ts, tz, tm from p2 where ts > '2020-02-01 10:00:00.123456' order by 1
insert into c(id, ts) select id+10, ts from (select id, ts from p where id<4) x
select id, ts from c where ts = '2020-02-01 10:00:00.123457' order by 1
update c set ts = x.ts from (select id, ts from p) x where x.id = 3 and c.id = 1
select id, ts from c where id=1
update c set ts = (select ts from p where id=2) where id=1 returning id, ts
with d as (delete from c using (select ts from p where id=2) x where c.ts = x.ts returning c.id) select id from d order by id
select id from p where ts = (select max(ts) from p where id<4)
select id from p where ts in (select ts from c) order by 1
select id from p where exists (select 1 from c where c.ts = p.ts) order by 1
select id, (select c.ts from c where c.id=p.id) from p order by 1
select id, (select count(*) from c where c.ts < p.ts) from p order by 1
select ts::text, tz::text from (select * from p) x order by id
select extract(microseconds from ts) from (select * from p where id<4) x order by id
select x.r from (select row(ts, tz) r from p where id=2) x
select to_json(x) from (select id, ts, tz from p where id=2) x
select row_to_json(p) from p where id=2
select jsonb_agg(ts) from (select ts from p where id<3 order by id) x
select coalesce(ts, 'epoch') from (select * from p) x order by id
select case when ts > '2020-01-15' then 'late' else 'early' end from (select * from p) x order by id
select x.ts from (values (timestamp '2020-01-01 00:00:00.000001'), ('2020-01-01 00:00:00.000002')) x(ts) where x.ts > '2020-01-01 00:00:00.000001'
select x.ts from (select ts + interval '1 microsecond' ts from p where id<4) x where x.ts = '2020-02-01 10:00:00.123457'
select date_trunc('hour', ts), count(*) from (select * from p where id<4) x group by 1 order by 1
select id from p left join (select pid, ts from c) x on x.pid=p.id and x.ts > '2020-01-15' order by 1
select p.id, x.ts from p left join (select pid, ts from c) x on x.pid=p.id and x.ts > '2020-01-15' order by 1
select p.id, x.ts from p, lateral (select ts from c where c.pid=p.id and c.ts >= p.ts) x order by 1
select t.ts from (select ts from p order by ts desc nulls last limit 3) t order by ts
set timezone='America/New_York'
select id, tz from (select id, tz from p) x where tz = '2020-01-01 05:00' order by 1
select tz, count(*) from (select tz from p union all select tz from p) x group by tz order by 1
select x.tz::text from (select tz from p) x order by tz
select max(tz)::text from (select tz from p) x
select x.tz - y.tz from (select tz from p where id=3) x, (select tz from p where id=2) y
create function f1(timestamp) returns timestamp language sql as 'select $1 + interval ''1 microsecond'''
select f1(ts) from (select ts from p where id=2) x
create function f2() returns setof p language sql as 'select * from p'
select id, ts, tz from f2() where ts > '2020-02-01 10:00:00.123456' order by 1
do $$ declare r record; begin for r in select ts, tz from p where id=2 loop insert into p2(id, ts, tz) values (77, r.ts, r.tz); end loop; end $$
select ts, tz from p2 where id=77
begin
declare k cursor for select ts, tz from p order by id
fetch 3 from k
commit
SET search_path = public
SET search_path = ddt1, public
create table p(id int primary key, ts timestamp)
create table c(id int primary key, ts timestamp)
insert into p values (1,'2020-01-01 10:00'),(2,'2020-02-01 10:00:00.123456'),(3,'2020-02-01 10:00:00.123457')
insert into c select id, ts from p where id <> 2
select id from p where ts in (select ts from c) order by 1
select id from p where ts in (select ts from c offset 0) order by 1
select id from p where ts = any(select ts from c) order by 1
select id from p where ts not in (select ts from c) order by 1
select id from p where exists (select 1 from c where c.ts = p.ts) order by 1
select id from p where not exists (select 1 from c where c.ts = p.ts) order by 1
select id from p where exists (select 1 from c where c.ts > p.ts) order by 1
select id from p where exists (select 1 from c where c.ts = p.ts and c.id > 0 offset 0) order by 1
select id, (select c.id from c where c.ts = p.ts) from p order by 1
select id, ts in (select ts from c) from p order by 1
select id from p where ts in ('2020-02-01 10:00:00.123457', '2020-01-01 10:00')
select id from p where ts = any('{2020-02-01 10:00:00.123457}'::timestamp[])
select id from p where ts = any(array(select ts from c)) order by 1
select id from p where (id, ts) in (select id, ts from c) order by 1
select id from p where (id, ts) = (3, '2020-02-01 10:00:00.123457')
select id from p where ts > all(select ts from c where id = 1) order by 1
SET search_path = public
SET search_path = ddt2, public
create table p(id int primary key, ts timestamp, tm time, n int)
create table c(id int primary key, pid int)
insert into p values (1,'2020-01-01 10:00','10:00',5),(2,'2020-02-01 10:00:00.123456','11:00',6)
insert into c values (1,1),(2,2)
select id, ts from p where ts > '2019-01-01'
select p.id from p join c on p.id=c.pid
select p.id, p.ts from p join c on p.id=c.pid
select p.id from p join c on p.id=c.pid where p.n > 5
select p.id from p join c on p.id=c.pid where p.ts > '2019-01-01'
select p.id, p.ts from p join c on p.id=c.pid where p.ts > '2019-01-01'
select p.id from p join c on p.id=c.pid where p.ts is not null
select p.id from p join c on p.id=c.pid where p.ts + interval '1 day' > '2019-01-01'
select p.id from p join c on p.id=c.pid where p.ts > '2019-01-01' and p.n > 0
select p.id from p, (select 1 as pid) c where p.id=c.pid and p.ts > '2019-01-01'
set enable_hashjoin=off
select p.id from p join c on p.id=c.pid where p.ts > '2019-01-01'
SET search_path = public
# Leave nothing for the next corpus's catalogue reads to find.
set search_path = public
set client_min_messages = warning
drop schema if exists ddt cascade
drop schema if exists ddt1 cascade
drop schema if exists ddt2 cascade
