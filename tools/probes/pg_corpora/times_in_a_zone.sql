# A timestamptz inside a range, a row, JSON or a COPY, in a session that is not
# in UTC: the same instant, written in the session's zone. And lower() / upper()
# of a range column, which are its bounds.
set search_path = tiz
set timezone='UTC'
set timezone='UTC'
create table ct(dev int, ts timestamptz, t2 timestamptz);
insert into ct values(1,'2026-01-01 00:00:00.123456+00','2026-01-01 00:00:00.123456+00');
set timezone='Asia/Kolkata';
select ts from ct;
select ts::text from ct;
select tstzrange(ts,t2,'[]')::text from ct;
select tstzrange(ts,t2,'[]') from ct;
select jsonb_build_object('a',ts) from ct;
select json_build_object('a',ts) from ct;
select to_jsonb(ts), to_json(ts) from ct;
select row_to_json(ct) from ct;
select to_jsonb(ct) from ct;
select json_agg(ts) from ct;
select jsonb_agg(ct) from ct;
select json_object_agg(dev,ts) from ct;
select array_to_json(array[ts]) from ct;
select format('%s',ts) from ct;
select 'x'||ts from ct;
select concat(ts,'') from ct;
select string_agg(ts::text,',') from ct;
select array[ts]::text from ct;
select row(ts)::text from ct;
select upper(tstzrange(ts,t2,'[]')) from ct;
select '[2026-01-01 00:00,2026-01-02 00:00]'::tstzrange::text;
select '[2026-01-01 00:00,2026-01-02 00:00]'::tstzrange;
select json_build_object('r',tstzrange(ts,t2,'[]')) from ct;
select quote_literal(ts) from ct;
select max(ts)::text from ct;
create table tr(r tstzrange, j jsonb);
insert into tr select tstzrange(ts,t2,'[]'), jsonb_build_object('a',ts) from ct;
select * from tr;
select r::text, j->>'a' from tr;
drop schema tiz cascade
create schema tiz
set timezone='UTC'
create table ct(dev int, ts timestamptz, t2 timestamptz);
insert into ct values(1,'2026-01-01 00:00:00.123456+00','2026-01-01 00:00:00+00');
set timezone='Asia/Kolkata';
select ct::text from ct;
select (ct).ts from ct;
select (ct).ts::text from ct;
select row_to_json(x) from (select ts,t2 from ct) x;
select row_to_json(x)::text from (select ts,t2 from ct) x;
select row_to_json(row(ts,t2)) from ct;
select (x).ts from (select ct as x from ct) y;
select upper(tstzrange(ts,t2+interval '1 day','[]')) from ct;
select lower(tstzrange(ts,t2+interval '1 day','[]')) from ct;
select lower(tstzrange(ts,t2+interval '1 day','[]'))=ts from ct;
select ts <@ tstzrange(ts,t2+interval '1 day','[]') from ct;
select upper('[2026-01-01 00:00,2026-01-02 00:00]'::tstzrange);
select lower(r) from (select tstzrange(ts,null) r from ct) x;
select tstzrange(ts,null) @> '2026-01-01 05:30:00.123456'::timestamptz from ct;
create table tr(r tstzrange);
insert into tr select tstzrange(ts,t2+interval '1 day') from ct;
select lower(r),upper(r) from tr;
select r from tr where r @> '2026-01-01 05:31'::timestamptz;
select ct from ct where ct = row(1,'2026-01-01 05:30:00.123456'::timestamptz,'2026-01-01 05:30:00'::timestamptz)::ct;
select upper(tstzmultirange(tstzrange(ts,t2+interval '1 day'))) from ct;
select lower_inc(tstzrange(ts,t2+interval '1 day')) from ct;
select range_merge(tstzrange(ts,t2+interval '1 day'),tstzrange(ts,null)) from ct;
select '{[2026-01-01 00:00,2026-01-02 00:00]}'::tstzmultirange;
select array[tstzrange(ts,null)] from ct;
drop schema tiz cascade
create schema tiz
set timezone='UTC'
create table r(a int4range, b tsrange, c tstzrange, d daterange, n numrange);
insert into r values('[1,5)','[2026-01-01,2026-01-02)','[2026-01-01,2026-01-02)','[2026-01-01,2026-01-02)','[1.5,2.5]');
select lower(a),upper(a) from r;
select lower(b),upper(b) from r;
select lower(c),upper(c) from r;
select lower(d),upper(d) from r;
select lower(n),upper(n) from r;
select lower(x.a),upper(x.b),lower(x.c) from (select * from r) x;
create table q(id int, r int, constraint qk primary key(id), constraint qr unique(id,r)) partition by list(id);
create table q1 partition of q for values in (1,2);
create table q9(id int not null, r int);
alter table q attach partition q9 for values in (9);
insert into q values(9,1);
insert into q values(9,1);
drop schema tiz cascade
create schema tiz
set timezone='UTC'
create table r(a int4range, c tstzrange);
insert into r values('[1,5)','[2026-01-01,2026-01-02)');
select isempty(a), upper_inc(a) from r;
select a && int4range(2,3), a @> 3, a*int4range(2,9) from r;
select * from r where lower(a)=1;
select range_merge(a,int4range(9,10)) from r;
drop schema tiz cascade
create schema tiz
set timezone='UTC'
create table r(a int4range, c tstzrange);
insert into r values('[1,5)','[2026-01-01,2026-01-02)');
select lower(a) from r;
select lower(a)+1 from r;
select lower(a), 1 from r where lower(a)=1;
select upper(c) - lower(c) from r;
select lower(c) from r order by lower(c);
select max(lower(c)) from r;
select r.*, lower(r.a) as lo from r;
drop schema tiz cascade
create schema tiz
set timezone='UTC'
create table ct(dev int, ts timestamptz);
insert into ct values(1,'2026-01-01 00:00:00.123456+00');
set timezone='Asia/Kolkata';
select row(1,'2026-01-01 00:00+00'::timestamptz)::ct;
select row(1,ts)::ct from ct;
select row(1,ts)::ct::text from ct;
select (1,ts)::ct from ct;
select ct from ct;
drop schema tiz cascade
create schema tiz
set timezone='UTC'
create table t(id int, r tstzrange, m tstzmultirange);
set timezone='Asia/Kolkata';
insert into t values(1,'[2026-01-01 00:00,2026-01-02 00:00)','{[2026-01-01 00:00,2026-01-02 00:00)}'),(2,'[2026-01-01 12:00,2026-01-03 00:00)','{[2026-01-01 12:00,2026-01-03 00:00)}'),(3,'empty','{}'),(4,'[2026-01-05,)',null);
select * from t order by id;
select id, r * '[2026-01-01 06:00,2026-01-01 18:00)' from t order by id;
select id, r * '[2026-01-01 06:00,2026-01-01 18:00)'::tstzrange from t order by id;
select id from t where r && '[2026-01-02 00:00,2026-01-02 01:00)' order by id;
select id from t where r && '[2026-01-02 00:00,2026-01-02 01:00)'::tstzrange order by id;
select id from t where r @> '2026-01-02 00:00'::timestamptz order by id;
select id from t where r @> '2026-01-01 23:59:59'::timestamptz order by id;
select id from t where r = '[2026-01-01 00:00,2026-01-02 00:00)' order by id;
select id from t where r << '[2026-01-02 00:00,2026-01-03 00:00)' order by id;
select range_agg(r) from t;
select range_intersect_agg(r) from t where id<3;
select a.r+b.r, a.r*b.r, a.r-b.r from t a, t b where a.id=1 and b.id=2;
select a.m+b.m, a.m*b.m, a.m-b.m from t a, t b where a.id=1 and b.id=2;
select range_merge(a.r,b.r) from t a, t b where a.id=1 and b.id=4;
select unnest(m) from t where id=1;
select id,lower(m),upper(m),lower(r),upper(r) from t order by id;
select id from t where m @> '2026-01-01 23:59:59'::timestamptz order by id;
select id from t where m && '[2026-01-02 00:00,2026-01-02 01:00)'::tstzrange order by id;
select a.id,b.id from t a join t b on a.r && b.r order by 1,2;
select a.id,b.id from t a join t b on a.r @> lower(b.r) order by 1,2;
select id, r -|- '[2026-01-02 00:00,2026-01-04 00:00)'::tstzrange from t order by id;
select extract(epoch from upper(r)-lower(r)) from t where id=1;
update t set r=tstzrange(lower(r),upper(r)+interval '1 hour') where id=1 returning r;
select multirange(r), tstzmultirange(r) from t where id=1;
create table ex(room int, during tstzrange, exclude using gist (during with &&));
insert into ex values(1,'[2026-01-01 00:00,2026-01-02 00:00)');
insert into ex values(1,'[2026-01-02 00:00,2026-01-03 00:00)');
insert into ex values(1,'[2026-01-01 23:59,2026-01-03 00:00)');
create index tg on t using gist(r);
select id from t where r && '[2026-01-02 02:00,2026-01-02 03:00)' order by id;
select case when r is null then null else r end from t order by id;
select coalesce(r,'empty') from t order by id;
select max(upper(r)) from t;
with x as (select r from t) select r from x order by lower(r) nulls first;
drop schema tiz cascade
create schema tiz
set timezone='UTC'
create table ct(dev int, ts timestamptz, t2 timestamptz, primary key(dev,ts))
insert into ct values(1,'2026-01-01 00:00:00.123456+00','2026-01-01 00:00:00.123456+00')
copy (select * from ct) to stdout
copy (select ts,t2 from ct) to stdout
copy ct to stdout
copy (select ts as x, t2 as y, dev from ct order by ts) to stdout
copy (select ts::timestamp, array[ts,t2] from ct order by ts) to stdout
copy (select max(ts), max(t2) from ct) to stdout
copy (select a.ts, a.t2 from ct a join ct b using (dev)) to stdout
create table pp(ts timestamp not null, id int, primary key(ts,id)) partition by range(ts)
create table pp1 partition of pp for values from ('2026-01-01') to ('2027-01-01')
insert into pp values('2026-02-01',1)
insert into pp values('2026-02-01',1)
insert into pp1 values('2026-02-01',1)
create table q(id int, r int, constraint qk primary key(id), unique(id,r)) partition by list(id)
create table q1 partition of q for values in (1,2)
insert into q values(1,1)
insert into q values(1,1)
insert into q values(1,2)
update q set id=1 where id=1
insert into q values(2,1)
update q set id=1 where id=2
insert into q values(1,2) on conflict(id) do update set id=2
set timezone='Asia/Kolkata'
copy ct to stdout
copy ct to stdout (format csv)
set datestyle='German'
copy ct to stdout
copy (select row(ts,1), jsonb_build_object('a',ts) from ct) to stdout
set datestyle='ISO'
set timezone='UTC'
