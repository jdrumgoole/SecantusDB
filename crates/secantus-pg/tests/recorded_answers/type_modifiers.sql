-- Every type with a modifier through sublinks, CASE, COALESCE, set operations,
-- views, groups and joins: what exprTypmod answers.
create table m (id int primary key, c char(3), v varchar(4), n numeric(6,2), ts timestamp(3), tz timestamptz(2), tm time(1), iv interval day to second(3), iy interval year to month, bi bit(4), bv varbit(6));
insert into m values (1, 'ab', 'abc', 1.5, '2024-03-10 01:02:03.456', '2024-03-10 01:02:03.45+00', '01:02:03.4', '1 day 02:03:04.5', '1 year 2 mons', b'1010', b'101'), (2, null, null, null, null, null, null, null, null, null, null);
create view vm as select * from m;
create view vs as select (select t.c from m t where t.id = s.id) x from m s;
create view vsc as select (select t.c from m t where t.id = s.id) x, id from m s;
create view vcc as select coalesce(c, c) x, case when id = 1 then c end y, id from m;
create view vuc as select c x from m union all select c from m;
create view vsv as select (select t.v from m t where t.id = s.id) x, id from m s;
create view vcv as select coalesce(v, v) x, case when id = 1 then v end y, id from m;
create view vuv as select v x from m union all select v from m;
create view vsn as select (select t.n from m t where t.id = s.id) x, id from m s;
create view vcn as select coalesce(n, n) x, case when id = 1 then n end y, id from m;
create view vun as select n x from m union all select n from m;
create view vsts as select (select t.ts from m t where t.id = s.id) x, id from m s;
create view vcts as select coalesce(ts, ts) x, case when id = 1 then ts end y, id from m;
create view vuts as select ts x from m union all select ts from m;
create view vstz as select (select t.tz from m t where t.id = s.id) x, id from m s;
create view vctz as select coalesce(tz, tz) x, case when id = 1 then tz end y, id from m;
create view vutz as select tz x from m union all select tz from m;
create view vstm as select (select t.tm from m t where t.id = s.id) x, id from m s;
create view vctm as select coalesce(tm, tm) x, case when id = 1 then tm end y, id from m;
create view vutm as select tm x from m union all select tm from m;
create view vsiv as select (select t.iv from m t where t.id = s.id) x, id from m s;
create view vciv as select coalesce(iv, iv) x, case when id = 1 then iv end y, id from m;
create view vuiv as select iv x from m union all select iv from m;
create view vsiy as select (select t.iy from m t where t.id = s.id) x, id from m s;
create view vciy as select coalesce(iy, iy) x, case when id = 1 then iy end y, id from m;
create view vuiy as select iy x from m union all select iy from m;
create view vsbi as select (select t.bi from m t where t.id = s.id) x, id from m s;
create view vcbi as select coalesce(bi, bi) x, case when id = 1 then bi end y, id from m;
create view vubi as select bi x from m union all select bi from m;
create view vsbv as select (select t.bv from m t where t.id = s.id) x, id from m s;
create view vcbv as select coalesce(bv, bv) x, case when id = 1 then bv end y, id from m;
create view vubv as select bv x from m union all select bv from m;
select x from (select (select t.c from m t where t.id = s.id) x from m s) q order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x, count(*) from (select (select t.c from m t where t.id = s.id) x from m s) q group by x order by x;
--: x bpchar(7), count int8
--| ab  | 1
--| ~ | 1
select distinct x from (select (select t.c from m t where t.id = s.id) x from m s) q order by x;
--: x bpchar(7)
--| ab 
--| ~
select max(x) from (select (select t.c from m t where t.id = s.id) x from m s) q;
--: max bpchar
--| ab 
select x from (select case when id = 1 then c else null end x from m) q order by 1;
--: x bpchar
--| ab 
--| ~
select x from (select case when id = 1 then c end x from m) q order by 1;
--: x bpchar
--| ab 
--| ~
select x from (select case when id = 1 then c else c end x from m) q group by x order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x from (select coalesce(c, c) x from m) q order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x from (select coalesce(c, 'ab') x from m) q order by 1;
--: x bpchar
--| ab 
--| ab
select x from (select coalesce(c, 'ab'::char(3)) x from m) q group by x order by 1;
--: x bpchar(7)
--| ab 
select x from (select greatest(c, c) x from m) q order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x from (select nullif(c, 'ab') x from m) q order by 1;
--: x bpchar(7)
--| ~
--| ~
select x from (select c x from m union all select c from m) q order by 1;
--: x bpchar(7)
--| ab 
--| ab 
--| ~
--| ~
select x from (select c x from m union select c from m) q order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x from (select c x from m union all select null) q order by 1;
--: x bpchar
--| ab 
--| ~
--| ~
select x from (select c x from m union all select 'ab'::char(3)) q group by x order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x from (select 'ab'::char(3) x from m) q order by 1;
--: x bpchar(7)
--| ab 
--| ab 
select x from (select 'ab'::char(3) x from m) q group by x order by 1;
--: x bpchar(7)
--| ab 
select x from (select (array[c, c])[1] x from m) q order by 1;
--: x bpchar(7)
--| ab 
--| ~
select array[x] from (select c x from m) q order by 1;
--: array _bpchar(7)
--| {"ab "}
--| {NULL}
select c from vm order by 1;
--: c bpchar(7)
--| ab 
--| ~
select c, count(*) from vm group by 1 order by 1;
--: c bpchar(7), count int8
--| ab  | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vsc limit 1);
--: x bpchar(7)
--| ab 
select x from vsc order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x, count(*) from vsc group by x order by 1;
--: x bpchar(7), count int8
--| ab  | 1
--| ~ | 1
select x from vcc order by 1;
--: x bpchar(7)
--| ab 
--| ~
select y from vcc order by 1;
--: y bpchar
--| ab 
--| ~
select distinct x from vcc order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x from vuc order by 1;
--: x bpchar(7)
--| ab 
--| ab 
--| ~
--| ~
select x, count(*) from vuc group by x order by 1;
--: x bpchar(7), count int8
--| ab  | 2
--| ~ | 2
select q.x from m left join (select coalesce(c, c) x, id from m) q on q.id = m.id + 1 order by 1;
--: x bpchar(7)
--| ~
--| ~
select q.x from m left join vcc q on q.id = m.id + 1 order by 1;
--: x bpchar(7)
--| ~
--| ~
select q.x, count(*) from m left join vsc q on q.id = m.id + 1 group by 1 order by 1;
--: x bpchar(7), count int8
--| ~ | 2
with c as materialized (select (select t.c from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x bpchar(7)
--| ab 
--| ~
with c as (select (select t.c from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select (select t.c from m t where t.id = s.id)) x from m s order by 1;
--: x bpchar(7)
--| ab 
--| ~
select min(c) from m;
--: min bpchar
--| ab 
select x from (select lag(c) over (order by id) x from m) q order by 1;
--: x bpchar
--| ab 
--| ~
select lag(c) over (order by id) from m order by 1;
--: lag bpchar
--| ab 
--| ~
select first_value(x) over (order by x) from (select (select t.c from m t where t.id = s.id) x from m s) q order by 1;
--: first_value bpchar
--| ab 
--| ab 
select l.x from m, lateral (select m.c as x) l order by 1;
--: x bpchar(7)
--| ab 
--| ~
select l.x from m, lateral (select (select m.c) as x) l group by l.x order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x from (values ('ab'::char(3))) v(x);
--: x bpchar(7)
--| ab 
select x from (values ('ab'::char(3)), (null)) v(x) order by 1;
--: x bpchar
--| ab 
--| ~
select coalesce(x, x) from (select (select t.c from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce bpchar(7)
--| ab 
--| ~
select case when true then x end from (select (select t.c from m t where t.id = s.id) x from m s) q order by 1;
--: case bpchar
--| ab 
--| ~
select x from (select (select t.c from m t where t.id = s.id) x from m s) q union select c from m order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select c from m where id = 1);
--: c bpchar(7)
--| ab 
select (select c from m where id = 1) as x from m group by 1 order by 1;
--: x bpchar(7)
--| ab 
select (select x from (select c x from m where id = 1) q) from m order by 1;
--: x bpchar(7)
--| ab 
--| ab 
select (select s.c) x, count(*) from m s group by 1 order by 1;
--: x bpchar(7), count int8
--| ab  | 1
--| ~ | 1
select exists (select 1 from m t where t.c = s.c) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.c from m t where t.id = s.id), s.c) from m s order by 1;
--: coalesce bpchar(7)
--| ab 
--| ~
select array(select t.c from m t where t.id = s.id) from m s order by s.id;
--: array _bpchar(7)
--| {"ab "}
--| {NULL}
select x from (select (select t.c from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x bpchar(7)
--| ab 
--| ~
select array[x] from (select (select t.c from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _bpchar(7)
--| {"ab "}
--| {NULL}
select coalesce(x, x) from (select (select t.c from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce bpchar(7)
--| ab 
--| ~
select l.x from m left join lateral (select t.c as x from m t where t.c = m.c) l on true order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (q).x from (select (select t.c from m t where t.id = s.id) x from m s) q order by 1;
--: x bpchar(7)
--| ab 
--| ~
select x from (select (select t.v from m t where t.id = s.id) x from m s) q order by 1;
--: x varchar(8)
--| abc
--| ~
select x, count(*) from (select (select t.v from m t where t.id = s.id) x from m s) q group by x order by x;
--: x varchar(8), count int8
--| abc | 1
--| ~ | 1
select distinct x from (select (select t.v from m t where t.id = s.id) x from m s) q order by x;
--: x varchar(8)
--| abc
--| ~
select max(x) from (select (select t.v from m t where t.id = s.id) x from m s) q;
--: max text
--| abc
select x from (select case when id = 1 then v else null end x from m) q order by 1;
--: x varchar
--| abc
--| ~
select x from (select case when id = 1 then v end x from m) q order by 1;
--: x varchar
--| abc
--| ~
select x from (select case when id = 1 then v else v end x from m) q group by x order by 1;
--: x varchar(8)
--| abc
--| ~
select x from (select coalesce(v, v) x from m) q order by 1;
--: x varchar(8)
--| abc
--| ~
select x from (select coalesce(v, 'abc') x from m) q order by 1;
--: x varchar
--| abc
--| abc
select x from (select coalesce(v, 'abc'::varchar(4)) x from m) q group by x order by 1;
--: x varchar(8)
--| abc
select x from (select greatest(v, v) x from m) q order by 1;
--: x varchar(8)
--| abc
--| ~
select x from (select nullif(v, 'abc') x from m) q order by 1;
--: x text
--| ~
--| ~
select x from (select v x from m union all select v from m) q order by 1;
--: x varchar(8)
--| abc
--| abc
--| ~
--| ~
select x from (select v x from m union select v from m) q order by 1;
--: x varchar(8)
--| abc
--| ~
select x from (select v x from m union all select null) q order by 1;
--: x varchar
--| abc
--| ~
--| ~
select x from (select v x from m union all select 'abc'::varchar(4)) q group by x order by 1;
--: x varchar(8)
--| abc
--| ~
select x from (select 'abc'::varchar(4) x from m) q order by 1;
--: x varchar(8)
--| abc
--| abc
select x from (select 'abc'::varchar(4) x from m) q group by x order by 1;
--: x varchar(8)
--| abc
select x from (select (array[v, v])[1] x from m) q order by 1;
--: x varchar(8)
--| abc
--| ~
select array[x] from (select v x from m) q order by 1;
--: array _varchar(8)
--| {abc}
--| {NULL}
select v from vm order by 1;
--: v varchar(8)
--| abc
--| ~
select v, count(*) from vm group by 1 order by 1;
--: v varchar(8), count int8
--| abc | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vsv limit 1);
--: x varchar(8)
--| abc
select x from vsv order by 1;
--: x varchar(8)
--| abc
--| ~
select x, count(*) from vsv group by x order by 1;
--: x varchar(8), count int8
--| abc | 1
--| ~ | 1
select x from vcv order by 1;
--: x varchar(8)
--| abc
--| ~
select y from vcv order by 1;
--: y varchar
--| abc
--| ~
select distinct x from vcv order by 1;
--: x varchar(8)
--| abc
--| ~
select x from vuv order by 1;
--: x varchar(8)
--| abc
--| abc
--| ~
--| ~
select x, count(*) from vuv group by x order by 1;
--: x varchar(8), count int8
--| abc | 2
--| ~ | 2
select q.x from m left join (select coalesce(v, v) x, id from m) q on q.id = m.id + 1 order by 1;
--: x varchar(8)
--| ~
--| ~
select q.x from m left join vcv q on q.id = m.id + 1 order by 1;
--: x varchar(8)
--| ~
--| ~
select q.x, count(*) from m left join vsv q on q.id = m.id + 1 group by 1 order by 1;
--: x varchar(8), count int8
--| ~ | 2
with c as materialized (select (select t.v from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x varchar(8)
--| abc
--| ~
with c as (select (select t.v from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x varchar(8)
--| abc
--| ~
select (select (select t.v from m t where t.id = s.id)) x from m s order by 1;
--: x varchar(8)
--| abc
--| ~
select (select max(v) from m);
--: max text
--| abc
select min(v) from m;
--: min text
--| abc
select x from (select min(v) x from m group by id) q group by x order by 1;
--: x text
--| abc
--| ~
select x from (select lag(v) over (order by id) x from m) q order by 1;
--: x varchar
--| abc
--| ~
select lag(v) over (order by id) from m order by 1;
--: lag varchar
--| abc
--| ~
select first_value(x) over (order by x) from (select (select t.v from m t where t.id = s.id) x from m s) q order by 1;
--: first_value varchar
--| abc
--| abc
select l.x from m, lateral (select m.v as x) l order by 1;
--: x varchar(8)
--| abc
--| ~
select l.x from m, lateral (select (select m.v) as x) l group by l.x order by 1;
--: x varchar(8)
--| abc
--| ~
select x from (values ('abc'::varchar(4))) v(x);
--: x varchar(8)
--| abc
select x from (values ('abc'::varchar(4)), (null)) v(x) order by 1;
--: x varchar
--| abc
--| ~
select coalesce(x, x) from (select (select t.v from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce varchar(8)
--| abc
--| ~
select case when true then x end from (select (select t.v from m t where t.id = s.id) x from m s) q order by 1;
--: case varchar
--| abc
--| ~
select x from (select (select t.v from m t where t.id = s.id) x from m s) q union select v from m order by 1;
--: x varchar(8)
--| abc
--| ~
select (select v from m where id = 1);
--: v varchar(8)
--| abc
select (select v from m where id = 1) as x from m group by 1 order by 1;
--: x varchar(8)
--| abc
select (select x from (select v x from m where id = 1) q) from m order by 1;
--: x varchar(8)
--| abc
--| abc
select (select s.v) x, count(*) from m s group by 1 order by 1;
--: x varchar(8), count int8
--| abc | 1
--| ~ | 1
select exists (select 1 from m t where t.v = s.v) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.v from m t where t.id = s.id), s.v) from m s order by 1;
--: coalesce varchar(8)
--| abc
--| ~
select array(select t.v from m t where t.id = s.id) from m s order by s.id;
--: array _varchar(8)
--| {abc}
--| {NULL}
select x from (select (select t.v from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x varchar(8)
--| abc
--| ~
select array[x] from (select (select t.v from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _varchar(8)
--| {abc}
--| {NULL}
select coalesce(x, x) from (select (select t.v from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce varchar(8)
--| abc
--| ~
select l.x from m left join lateral (select t.v as x from m t where t.v = m.v) l on true order by 1;
--: x varchar(8)
--| abc
--| ~
select (q).x from (select (select t.v from m t where t.id = s.id) x from m s) q order by 1;
--: x varchar(8)
--| abc
--| ~
select x from (select (select t.n from m t where t.id = s.id) x from m s) q order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x, count(*) from (select (select t.n from m t where t.id = s.id) x from m s) q group by x order by x;
--: x numeric(393222), count int8
--| 1.50 | 1
--| ~ | 1
select distinct x from (select (select t.n from m t where t.id = s.id) x from m s) q order by x;
--: x numeric(393222)
--| 1.50
--| ~
select max(x) from (select (select t.n from m t where t.id = s.id) x from m s) q;
--: max numeric
--| 1.50
select x from (select case when id = 1 then n else null end x from m) q order by 1;
--: x numeric
--| 1.50
--| ~
select x from (select case when id = 1 then n end x from m) q order by 1;
--: x numeric
--| 1.50
--| ~
select x from (select case when id = 1 then n else n end x from m) q group by x order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x from (select coalesce(n, n) x from m) q order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x from (select coalesce(n, 1.5) x from m) q order by 1;
--: x numeric
--| 1.50
--| 1.5
select x from (select coalesce(n, 1.5::numeric(6,2)) x from m) q group by x order by 1;
--: x numeric(393222)
--| 1.50
select x from (select greatest(n, n) x from m) q order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x from (select nullif(n, 1.5) x from m) q order by 1;
--: x numeric(393222)
--| ~
--| ~
select x from (select n x from m union all select n from m) q order by 1;
--: x numeric(393222)
--| 1.50
--| 1.50
--| ~
--| ~
select x from (select n x from m union select n from m) q order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x from (select n x from m union all select null) q order by 1;
--: x numeric
--| 1.50
--| ~
--| ~
select x from (select n x from m union all select 1.5::numeric(6,2)) q group by x order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x from (select 1.5::numeric(6,2) x from m) q order by 1;
--: x numeric(393222)
--| 1.50
--| 1.50
select x from (select 1.5::numeric(6,2) x from m) q group by x order by 1;
--: x numeric(393222)
--| 1.50
select x from (select (array[n, n])[1] x from m) q order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select array[x] from (select n x from m) q order by 1;
--: array _numeric(393222)
--| {1.50}
--| {NULL}
select n from vm order by 1;
--: n numeric(393222)
--| 1.50
--| ~
select n, count(*) from vm group by 1 order by 1;
--: n numeric(393222), count int8
--| 1.50 | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vsn limit 1);
--: x numeric(393222)
--| 1.50
select x from vsn order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x, count(*) from vsn group by x order by 1;
--: x numeric(393222), count int8
--| 1.50 | 1
--| ~ | 1
select x from vcn order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select y from vcn order by 1;
--: y numeric
--| 1.50
--| ~
select distinct x from vcn order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x from vun order by 1;
--: x numeric(393222)
--| 1.50
--| 1.50
--| ~
--| ~
select x, count(*) from vun group by x order by 1;
--: x numeric(393222), count int8
--| 1.50 | 2
--| ~ | 2
select q.x from m left join (select coalesce(n, n) x, id from m) q on q.id = m.id + 1 order by 1;
--: x numeric(393222)
--| ~
--| ~
select q.x from m left join vcn q on q.id = m.id + 1 order by 1;
--: x numeric(393222)
--| ~
--| ~
select q.x, count(*) from m left join vsn q on q.id = m.id + 1 group by 1 order by 1;
--: x numeric(393222), count int8
--| ~ | 2
with c as materialized (select (select t.n from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x numeric(393222)
--| 1.50
--| ~
with c as (select (select t.n from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select (select (select t.n from m t where t.id = s.id)) x from m s order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select (select max(n) from m);
--: max numeric
--| 1.50
select min(n) from m;
--: min numeric
--| 1.50
select x from (select min(n) x from m group by id) q group by x order by 1;
--: x numeric
--| 1.50
--| ~
select x from (select lag(n) over (order by id) x from m) q order by 1;
--: x numeric
--| 1.50
--| ~
select lag(n) over (order by id) from m order by 1;
--: lag numeric
--| 1.50
--| ~
select first_value(x) over (order by x) from (select (select t.n from m t where t.id = s.id) x from m s) q order by 1;
--: first_value numeric
--| 1.50
--| 1.50
select l.x from m, lateral (select m.n as x) l order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select l.x from m, lateral (select (select m.n) as x) l group by l.x order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x from (values (1.5::numeric(6,2))) v(x);
--: x numeric(393222)
--| 1.50
select x from (values (1.5::numeric(6,2)), (null)) v(x) order by 1;
--: x numeric
--| 1.50
--| ~
select coalesce(x, x) from (select (select t.n from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce numeric(393222)
--| 1.50
--| ~
select case when true then x end from (select (select t.n from m t where t.id = s.id) x from m s) q order by 1;
--: case numeric
--| 1.50
--| ~
select x from (select (select t.n from m t where t.id = s.id) x from m s) q union select n from m order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select (select n from m where id = 1);
--: n numeric(393222)
--| 1.50
select (select n from m where id = 1) as x from m group by 1 order by 1;
--: x numeric(393222)
--| 1.50
select (select x from (select n x from m where id = 1) q) from m order by 1;
--: x numeric(393222)
--| 1.50
--| 1.50
select (select s.n) x, count(*) from m s group by 1 order by 1;
--: x numeric(393222), count int8
--| 1.50 | 1
--| ~ | 1
select exists (select 1 from m t where t.n = s.n) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.n from m t where t.id = s.id), s.n) from m s order by 1;
--: coalesce numeric(393222)
--| 1.50
--| ~
select array(select t.n from m t where t.id = s.id) from m s order by s.id;
--: array _numeric(393222)
--| {1.50}
--| {NULL}
select x from (select (select t.n from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select array[x] from (select (select t.n from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _numeric(393222)
--| {1.50}
--| {NULL}
select coalesce(x, x) from (select (select t.n from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce numeric(393222)
--| 1.50
--| ~
select l.x from m left join lateral (select t.n as x from m t where t.n = m.n) l on true order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select (q).x from (select (select t.n from m t where t.id = s.id) x from m s) q order by 1;
--: x numeric(393222)
--| 1.50
--| ~
select x from (select (select t.ts from m t where t.id = s.id) x from m s) q order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x, count(*) from (select (select t.ts from m t where t.id = s.id) x from m s) q group by x order by x;
--: x timestamp(3), count int8
--| 2024-03-10 01:02:03.456 | 1
--| ~ | 1
select distinct x from (select (select t.ts from m t where t.id = s.id) x from m s) q order by x;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select max(x) from (select (select t.ts from m t where t.id = s.id) x from m s) q;
--: max timestamp
--| 2024-03-10 01:02:03.456
select x from (select case when id = 1 then ts else null end x from m) q order by 1;
--: x timestamp
--| 2024-03-10 01:02:03.456
--| ~
select x from (select case when id = 1 then ts end x from m) q order by 1;
--: x timestamp
--| 2024-03-10 01:02:03.456
--| ~
select x from (select case when id = 1 then ts else ts end x from m) q group by x order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x from (select coalesce(ts, ts) x from m) q order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x from (select coalesce(ts, '2024-03-10 01:02:03.456') x from m) q order by 1;
--: x timestamp
--| 2024-03-10 01:02:03.456
--| 2024-03-10 01:02:03.456
select x from (select coalesce(ts, '2024-03-10 01:02:03.456'::timestamp(3)) x from m) q group by x order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
select x from (select greatest(ts, ts) x from m) q order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x from (select nullif(ts, '2024-03-10 01:02:03.456') x from m) q order by 1;
--: x timestamp(3)
--| ~
--| ~
select x from (select ts x from m union all select ts from m) q order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| 2024-03-10 01:02:03.456
--| ~
--| ~
select x from (select ts x from m union select ts from m) q order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x from (select ts x from m union all select null) q order by 1;
--: x timestamp
--| 2024-03-10 01:02:03.456
--| ~
--| ~
select x from (select ts x from m union all select '2024-03-10 01:02:03.456'::timestamp(3)) q group by x order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x from (select '2024-03-10 01:02:03.456'::timestamp(3) x from m) q order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| 2024-03-10 01:02:03.456
select x from (select '2024-03-10 01:02:03.456'::timestamp(3) x from m) q group by x order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
select x from (select (array[ts, ts])[1] x from m) q order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select array[x] from (select ts x from m) q order by 1;
--: array _timestamp(3)
--| {"2024-03-10 01:02:03.456"}
--| {NULL}
select ts from vm order by 1;
--: ts timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select ts, count(*) from vm group by 1 order by 1;
--: ts timestamp(3), count int8
--| 2024-03-10 01:02:03.456 | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vsts limit 1);
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
select x from vsts order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x, count(*) from vsts group by x order by 1;
--: x timestamp(3), count int8
--| 2024-03-10 01:02:03.456 | 1
--| ~ | 1
select x from vcts order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select y from vcts order by 1;
--: y timestamp
--| 2024-03-10 01:02:03.456
--| ~
select distinct x from vcts order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x from vuts order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| 2024-03-10 01:02:03.456
--| ~
--| ~
select x, count(*) from vuts group by x order by 1;
--: x timestamp(3), count int8
--| 2024-03-10 01:02:03.456 | 2
--| ~ | 2
select q.x from m left join (select coalesce(ts, ts) x, id from m) q on q.id = m.id + 1 order by 1;
--: x timestamp(3)
--| ~
--| ~
select q.x from m left join vcts q on q.id = m.id + 1 order by 1;
--: x timestamp(3)
--| ~
--| ~
select q.x, count(*) from m left join vsts q on q.id = m.id + 1 group by 1 order by 1;
--: x timestamp(3), count int8
--| ~ | 2
with c as materialized (select (select t.ts from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
with c as (select (select t.ts from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select (select (select t.ts from m t where t.id = s.id)) x from m s order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select (select max(ts) from m);
--: max timestamp
--| 2024-03-10 01:02:03.456
select min(ts) from m;
--: min timestamp
--| 2024-03-10 01:02:03.456
select x from (select min(ts) x from m group by id) q group by x order by 1;
--: x timestamp
--| 2024-03-10 01:02:03.456
--| ~
select x from (select lag(ts) over (order by id) x from m) q order by 1;
--: x timestamp
--| 2024-03-10 01:02:03.456
--| ~
select lag(ts) over (order by id) from m order by 1;
--: lag timestamp
--| 2024-03-10 01:02:03.456
--| ~
select first_value(x) over (order by x) from (select (select t.ts from m t where t.id = s.id) x from m s) q order by 1;
--: first_value timestamp
--| 2024-03-10 01:02:03.456
--| 2024-03-10 01:02:03.456
select l.x from m, lateral (select m.ts as x) l order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select l.x from m, lateral (select (select m.ts) as x) l group by l.x order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x from (values ('2024-03-10 01:02:03.456'::timestamp(3))) v(x);
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
select x from (values ('2024-03-10 01:02:03.456'::timestamp(3)), (null)) v(x) order by 1;
--: x timestamp
--| 2024-03-10 01:02:03.456
--| ~
select coalesce(x, x) from (select (select t.ts from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select case when true then x end from (select (select t.ts from m t where t.id = s.id) x from m s) q order by 1;
--: case timestamp
--| 2024-03-10 01:02:03.456
--| ~
select x from (select (select t.ts from m t where t.id = s.id) x from m s) q union select ts from m order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select (select ts from m where id = 1);
--: ts timestamp(3)
--| 2024-03-10 01:02:03.456
select (select ts from m where id = 1) as x from m group by 1 order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
select (select x from (select ts x from m where id = 1) q) from m order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| 2024-03-10 01:02:03.456
select (select s.ts) x, count(*) from m s group by 1 order by 1;
--: x timestamp(3), count int8
--| 2024-03-10 01:02:03.456 | 1
--| ~ | 1
select exists (select 1 from m t where t.ts = s.ts) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.ts from m t where t.id = s.id), s.ts) from m s order by 1;
--: coalesce timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select array(select t.ts from m t where t.id = s.id) from m s order by s.id;
--: array _timestamp(3)
--| {"2024-03-10 01:02:03.456"}
--| {NULL}
select x from (select (select t.ts from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select array[x] from (select (select t.ts from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _timestamp(3)
--| {"2024-03-10 01:02:03.456"}
--| {NULL}
select coalesce(x, x) from (select (select t.ts from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select l.x from m left join lateral (select t.ts as x from m t where t.ts = m.ts) l on true order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select (q).x from (select (select t.ts from m t where t.id = s.id) x from m s) q order by 1;
--: x timestamp(3)
--| 2024-03-10 01:02:03.456
--| ~
select x from (select (select t.tz from m t where t.id = s.id) x from m s) q order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x, count(*) from (select (select t.tz from m t where t.id = s.id) x from m s) q group by x order by x;
--: x timestamptz(2), count int8
--| 2024-03-10 01:02:03.45+00 | 1
--| ~ | 1
select distinct x from (select (select t.tz from m t where t.id = s.id) x from m s) q order by x;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select max(x) from (select (select t.tz from m t where t.id = s.id) x from m s) q;
--: max timestamptz
--| 2024-03-10 01:02:03.45+00
select x from (select case when id = 1 then tz else null end x from m) q order by 1;
--: x timestamptz
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select case when id = 1 then tz end x from m) q order by 1;
--: x timestamptz
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select case when id = 1 then tz else tz end x from m) q group by x order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select coalesce(tz, tz) x from m) q order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select coalesce(tz, '2024-03-10 01:02:03.45+00') x from m) q order by 1;
--: x timestamptz
--| 2024-03-10 01:02:03.45+00
--| 2024-03-10 01:02:03.45+00
select x from (select coalesce(tz, '2024-03-10 01:02:03.45+00'::timestamptz(2)) x from m) q group by x order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
select x from (select greatest(tz, tz) x from m) q order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select nullif(tz, '2024-03-10 01:02:03.45+00') x from m) q order by 1;
--: x timestamptz(2)
--| ~
--| ~
select x from (select tz x from m union all select tz from m) q order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| 2024-03-10 01:02:03.45+00
--| ~
--| ~
select x from (select tz x from m union select tz from m) q order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select tz x from m union all select null) q order by 1;
--: x timestamptz
--| 2024-03-10 01:02:03.45+00
--| ~
--| ~
select x from (select tz x from m union all select '2024-03-10 01:02:03.45+00'::timestamptz(2)) q group by x order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select '2024-03-10 01:02:03.45+00'::timestamptz(2) x from m) q order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| 2024-03-10 01:02:03.45+00
select x from (select '2024-03-10 01:02:03.45+00'::timestamptz(2) x from m) q group by x order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
select x from (select (array[tz, tz])[1] x from m) q order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select array[x] from (select tz x from m) q order by 1;
--: array _timestamptz(2)
--| {"2024-03-10 01:02:03.45+00"}
--| {NULL}
select tz from vm order by 1;
--: tz timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select tz, count(*) from vm group by 1 order by 1;
--: tz timestamptz(2), count int8
--| 2024-03-10 01:02:03.45+00 | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vstz limit 1);
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
select x from vstz order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x, count(*) from vstz group by x order by 1;
--: x timestamptz(2), count int8
--| 2024-03-10 01:02:03.45+00 | 1
--| ~ | 1
select x from vctz order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select y from vctz order by 1;
--: y timestamptz
--| 2024-03-10 01:02:03.45+00
--| ~
select distinct x from vctz order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x from vutz order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| 2024-03-10 01:02:03.45+00
--| ~
--| ~
select x, count(*) from vutz group by x order by 1;
--: x timestamptz(2), count int8
--| 2024-03-10 01:02:03.45+00 | 2
--| ~ | 2
select q.x from m left join (select coalesce(tz, tz) x, id from m) q on q.id = m.id + 1 order by 1;
--: x timestamptz(2)
--| ~
--| ~
select q.x from m left join vctz q on q.id = m.id + 1 order by 1;
--: x timestamptz(2)
--| ~
--| ~
select q.x, count(*) from m left join vstz q on q.id = m.id + 1 group by 1 order by 1;
--: x timestamptz(2), count int8
--| ~ | 2
with c as materialized (select (select t.tz from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
with c as (select (select t.tz from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select (select (select t.tz from m t where t.id = s.id)) x from m s order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select (select max(tz) from m);
--: max timestamptz
--| 2024-03-10 01:02:03.45+00
select min(tz) from m;
--: min timestamptz
--| 2024-03-10 01:02:03.45+00
select x from (select min(tz) x from m group by id) q group by x order by 1;
--: x timestamptz
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select lag(tz) over (order by id) x from m) q order by 1;
--: x timestamptz
--| 2024-03-10 01:02:03.45+00
--| ~
select lag(tz) over (order by id) from m order by 1;
--: lag timestamptz
--| 2024-03-10 01:02:03.45+00
--| ~
select first_value(x) over (order by x) from (select (select t.tz from m t where t.id = s.id) x from m s) q order by 1;
--: first_value timestamptz
--| 2024-03-10 01:02:03.45+00
--| 2024-03-10 01:02:03.45+00
select l.x from m, lateral (select m.tz as x) l order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select l.x from m, lateral (select (select m.tz) as x) l group by l.x order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (values ('2024-03-10 01:02:03.45+00'::timestamptz(2))) v(x);
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
select x from (values ('2024-03-10 01:02:03.45+00'::timestamptz(2)), (null)) v(x) order by 1;
--: x timestamptz
--| 2024-03-10 01:02:03.45+00
--| ~
select coalesce(x, x) from (select (select t.tz from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select case when true then x end from (select (select t.tz from m t where t.id = s.id) x from m s) q order by 1;
--: case timestamptz
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select (select t.tz from m t where t.id = s.id) x from m s) q union select tz from m order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select (select tz from m where id = 1);
--: tz timestamptz(2)
--| 2024-03-10 01:02:03.45+00
select (select tz from m where id = 1) as x from m group by 1 order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
select (select x from (select tz x from m where id = 1) q) from m order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| 2024-03-10 01:02:03.45+00
select (select s.tz) x, count(*) from m s group by 1 order by 1;
--: x timestamptz(2), count int8
--| 2024-03-10 01:02:03.45+00 | 1
--| ~ | 1
select exists (select 1 from m t where t.tz = s.tz) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.tz from m t where t.id = s.id), s.tz) from m s order by 1;
--: coalesce timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select array(select t.tz from m t where t.id = s.id) from m s order by s.id;
--: array _timestamptz(2)
--| {"2024-03-10 01:02:03.45+00"}
--| {NULL}
select x from (select (select t.tz from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select array[x] from (select (select t.tz from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _timestamptz(2)
--| {"2024-03-10 01:02:03.45+00"}
--| {NULL}
select coalesce(x, x) from (select (select t.tz from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select l.x from m left join lateral (select t.tz as x from m t where t.tz = m.tz) l on true order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select (q).x from (select (select t.tz from m t where t.id = s.id) x from m s) q order by 1;
--: x timestamptz(2)
--| 2024-03-10 01:02:03.45+00
--| ~
select x from (select (select t.tm from m t where t.id = s.id) x from m s) q order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x, count(*) from (select (select t.tm from m t where t.id = s.id) x from m s) q group by x order by x;
--: x time(1), count int8
--| 01:02:03.4 | 1
--| ~ | 1
select distinct x from (select (select t.tm from m t where t.id = s.id) x from m s) q order by x;
--: x time(1)
--| 01:02:03.4
--| ~
select max(x) from (select (select t.tm from m t where t.id = s.id) x from m s) q;
--: max time
--| 01:02:03.4
select x from (select case when id = 1 then tm else null end x from m) q order by 1;
--: x time
--| 01:02:03.4
--| ~
select x from (select case when id = 1 then tm end x from m) q order by 1;
--: x time
--| 01:02:03.4
--| ~
select x from (select case when id = 1 then tm else tm end x from m) q group by x order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x from (select coalesce(tm, tm) x from m) q order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x from (select coalesce(tm, '01:02:03.4') x from m) q order by 1;
--: x time
--| 01:02:03.4
--| 01:02:03.4
select x from (select coalesce(tm, '01:02:03.4'::time(1)) x from m) q group by x order by 1;
--: x time(1)
--| 01:02:03.4
select x from (select greatest(tm, tm) x from m) q order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x from (select nullif(tm, '01:02:03.4') x from m) q order by 1;
--: x time(1)
--| ~
--| ~
select x from (select tm x from m union all select tm from m) q order by 1;
--: x time(1)
--| 01:02:03.4
--| 01:02:03.4
--| ~
--| ~
select x from (select tm x from m union select tm from m) q order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x from (select tm x from m union all select null) q order by 1;
--: x time
--| 01:02:03.4
--| ~
--| ~
select x from (select tm x from m union all select '01:02:03.4'::time(1)) q group by x order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x from (select '01:02:03.4'::time(1) x from m) q order by 1;
--: x time(1)
--| 01:02:03.4
--| 01:02:03.4
select x from (select '01:02:03.4'::time(1) x from m) q group by x order by 1;
--: x time(1)
--| 01:02:03.4
select x from (select (array[tm, tm])[1] x from m) q order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select array[x] from (select tm x from m) q order by 1;
--: array _time(1)
--| {01:02:03.4}
--| {NULL}
select tm from vm order by 1;
--: tm time(1)
--| 01:02:03.4
--| ~
select tm, count(*) from vm group by 1 order by 1;
--: tm time(1), count int8
--| 01:02:03.4 | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vstm limit 1);
--: x time(1)
--| 01:02:03.4
select x from vstm order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x, count(*) from vstm group by x order by 1;
--: x time(1), count int8
--| 01:02:03.4 | 1
--| ~ | 1
select x from vctm order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select y from vctm order by 1;
--: y time
--| 01:02:03.4
--| ~
select distinct x from vctm order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x from vutm order by 1;
--: x time(1)
--| 01:02:03.4
--| 01:02:03.4
--| ~
--| ~
select x, count(*) from vutm group by x order by 1;
--: x time(1), count int8
--| 01:02:03.4 | 2
--| ~ | 2
select q.x from m left join (select coalesce(tm, tm) x, id from m) q on q.id = m.id + 1 order by 1;
--: x time(1)
--| ~
--| ~
select q.x from m left join vctm q on q.id = m.id + 1 order by 1;
--: x time(1)
--| ~
--| ~
select q.x, count(*) from m left join vstm q on q.id = m.id + 1 group by 1 order by 1;
--: x time(1), count int8
--| ~ | 2
with c as materialized (select (select t.tm from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
with c as (select (select t.tm from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select (select (select t.tm from m t where t.id = s.id)) x from m s order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select (select max(tm) from m);
--: max time
--| 01:02:03.4
select min(tm) from m;
--: min time
--| 01:02:03.4
select x from (select min(tm) x from m group by id) q group by x order by 1;
--: x time
--| 01:02:03.4
--| ~
select x from (select lag(tm) over (order by id) x from m) q order by 1;
--: x time
--| 01:02:03.4
--| ~
select lag(tm) over (order by id) from m order by 1;
--: lag time
--| 01:02:03.4
--| ~
select first_value(x) over (order by x) from (select (select t.tm from m t where t.id = s.id) x from m s) q order by 1;
--: first_value time
--| 01:02:03.4
--| 01:02:03.4
select l.x from m, lateral (select m.tm as x) l order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select l.x from m, lateral (select (select m.tm) as x) l group by l.x order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x from (values ('01:02:03.4'::time(1))) v(x);
--: x time(1)
--| 01:02:03.4
select x from (values ('01:02:03.4'::time(1)), (null)) v(x) order by 1;
--: x time
--| 01:02:03.4
--| ~
select coalesce(x, x) from (select (select t.tm from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce time(1)
--| 01:02:03.4
--| ~
select case when true then x end from (select (select t.tm from m t where t.id = s.id) x from m s) q order by 1;
--: case time
--| 01:02:03.4
--| ~
select x from (select (select t.tm from m t where t.id = s.id) x from m s) q union select tm from m order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select (select tm from m where id = 1);
--: tm time(1)
--| 01:02:03.4
select (select tm from m where id = 1) as x from m group by 1 order by 1;
--: x time(1)
--| 01:02:03.4
select (select x from (select tm x from m where id = 1) q) from m order by 1;
--: x time(1)
--| 01:02:03.4
--| 01:02:03.4
select (select s.tm) x, count(*) from m s group by 1 order by 1;
--: x time(1), count int8
--| 01:02:03.4 | 1
--| ~ | 1
select exists (select 1 from m t where t.tm = s.tm) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.tm from m t where t.id = s.id), s.tm) from m s order by 1;
--: coalesce time(1)
--| 01:02:03.4
--| ~
select array(select t.tm from m t where t.id = s.id) from m s order by s.id;
--: array _time(1)
--| {01:02:03.4}
--| {NULL}
select x from (select (select t.tm from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select array[x] from (select (select t.tm from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _time(1)
--| {01:02:03.4}
--| {NULL}
select coalesce(x, x) from (select (select t.tm from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce time(1)
--| 01:02:03.4
--| ~
select l.x from m left join lateral (select t.tm as x from m t where t.tm = m.tm) l on true order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select (q).x from (select (select t.tm from m t where t.id = s.id) x from m s) q order by 1;
--: x time(1)
--| 01:02:03.4
--| ~
select x from (select (select t.iv from m t where t.id = s.id) x from m s) q order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x, count(*) from (select (select t.iv from m t where t.id = s.id) x from m s) q group by x order by x;
--: x interval(470286339), count int8
--| 1 day 02:03:04.5 | 1
--| ~ | 1
select distinct x from (select (select t.iv from m t where t.id = s.id) x from m s) q order by x;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select max(x) from (select (select t.iv from m t where t.id = s.id) x from m s) q;
--: max interval
--| 1 day 02:03:04.5
select x from (select case when id = 1 then iv else null end x from m) q order by 1;
--: x interval
--| 1 day 02:03:04.5
--| ~
select x from (select case when id = 1 then iv end x from m) q order by 1;
--: x interval
--| 1 day 02:03:04.5
--| ~
select x from (select case when id = 1 then iv else iv end x from m) q group by x order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x from (select coalesce(iv, iv) x from m) q order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x from (select coalesce(iv, '1 day 02:03:04.5') x from m) q order by 1;
--: x interval
--| 1 day 02:03:04.5
--| 1 day 02:03:04.5
select x from (select coalesce(iv, '1 day 02:03:04.5'::interval day to second(3)) x from m) q group by x order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
select x from (select greatest(iv, iv) x from m) q order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x from (select nullif(iv, '1 day 02:03:04.5') x from m) q order by 1;
--: x interval(470286339)
--| ~
--| ~
select x from (select iv x from m union all select iv from m) q order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| 1 day 02:03:04.5
--| ~
--| ~
select x from (select iv x from m union select iv from m) q order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x from (select iv x from m union all select null) q order by 1;
--: x interval
--| 1 day 02:03:04.5
--| ~
--| ~
select x from (select iv x from m union all select '1 day 02:03:04.5'::interval day to second(3)) q group by x order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x from (select '1 day 02:03:04.5'::interval day to second(3) x from m) q order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| 1 day 02:03:04.5
select x from (select '1 day 02:03:04.5'::interval day to second(3) x from m) q group by x order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
select x from (select (array[iv, iv])[1] x from m) q order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select array[x] from (select iv x from m) q order by 1;
--: array _interval(470286339)
--| {"1 day 02:03:04.5"}
--| {NULL}
select iv from vm order by 1;
--: iv interval(470286339)
--| 1 day 02:03:04.5
--| ~
select iv, count(*) from vm group by 1 order by 1;
--: iv interval(470286339), count int8
--| 1 day 02:03:04.5 | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vsiv limit 1);
--: x interval(470286339)
--| 1 day 02:03:04.5
select x from vsiv order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x, count(*) from vsiv group by x order by 1;
--: x interval(470286339), count int8
--| 1 day 02:03:04.5 | 1
--| ~ | 1
select x from vciv order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select y from vciv order by 1;
--: y interval
--| 1 day 02:03:04.5
--| ~
select distinct x from vciv order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x from vuiv order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| 1 day 02:03:04.5
--| ~
--| ~
select x, count(*) from vuiv group by x order by 1;
--: x interval(470286339), count int8
--| 1 day 02:03:04.5 | 2
--| ~ | 2
select q.x from m left join (select coalesce(iv, iv) x, id from m) q on q.id = m.id + 1 order by 1;
--: x interval(470286339)
--| ~
--| ~
select q.x from m left join vciv q on q.id = m.id + 1 order by 1;
--: x interval(470286339)
--| ~
--| ~
select q.x, count(*) from m left join vsiv q on q.id = m.id + 1 group by 1 order by 1;
--: x interval(470286339), count int8
--| ~ | 2
with c as materialized (select (select t.iv from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
with c as (select (select t.iv from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select (select (select t.iv from m t where t.id = s.id)) x from m s order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select (select max(iv) from m);
--: max interval
--| 1 day 02:03:04.5
select min(iv) from m;
--: min interval
--| 1 day 02:03:04.5
select x from (select min(iv) x from m group by id) q group by x order by 1;
--: x interval
--| 1 day 02:03:04.5
--| ~
select x from (select lag(iv) over (order by id) x from m) q order by 1;
--: x interval
--| 1 day 02:03:04.5
--| ~
select lag(iv) over (order by id) from m order by 1;
--: lag interval
--| 1 day 02:03:04.5
--| ~
select first_value(x) over (order by x) from (select (select t.iv from m t where t.id = s.id) x from m s) q order by 1;
--: first_value interval
--| 1 day 02:03:04.5
--| 1 day 02:03:04.5
select l.x from m, lateral (select m.iv as x) l order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select l.x from m, lateral (select (select m.iv) as x) l group by l.x order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x from (values ('1 day 02:03:04.5'::interval day to second(3))) v(x);
--: x interval(470286339)
--| 1 day 02:03:04.5
select x from (values ('1 day 02:03:04.5'::interval day to second(3)), (null)) v(x) order by 1;
--: x interval
--| 1 day 02:03:04.5
--| ~
select coalesce(x, x) from (select (select t.iv from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce interval(470286339)
--| 1 day 02:03:04.5
--| ~
select case when true then x end from (select (select t.iv from m t where t.id = s.id) x from m s) q order by 1;
--: case interval
--| 1 day 02:03:04.5
--| ~
select x from (select (select t.iv from m t where t.id = s.id) x from m s) q union select iv from m order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select (select iv from m where id = 1);
--: iv interval(470286339)
--| 1 day 02:03:04.5
select (select iv from m where id = 1) as x from m group by 1 order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
select (select x from (select iv x from m where id = 1) q) from m order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| 1 day 02:03:04.5
select (select s.iv) x, count(*) from m s group by 1 order by 1;
--: x interval(470286339), count int8
--| 1 day 02:03:04.5 | 1
--| ~ | 1
select exists (select 1 from m t where t.iv = s.iv) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.iv from m t where t.id = s.id), s.iv) from m s order by 1;
--: coalesce interval(470286339)
--| 1 day 02:03:04.5
--| ~
select array(select t.iv from m t where t.id = s.id) from m s order by s.id;
--: array _interval(470286339)
--| {"1 day 02:03:04.5"}
--| {NULL}
select x from (select (select t.iv from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select array[x] from (select (select t.iv from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _interval(470286339)
--| {"1 day 02:03:04.5"}
--| {NULL}
select coalesce(x, x) from (select (select t.iv from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce interval(470286339)
--| 1 day 02:03:04.5
--| ~
select l.x from m left join lateral (select t.iv as x from m t where t.iv = m.iv) l on true order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select (q).x from (select (select t.iv from m t where t.id = s.id) x from m s) q order by 1;
--: x interval(470286339)
--| 1 day 02:03:04.5
--| ~
select x from (select (select t.iy from m t where t.id = s.id) x from m s) q order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x, count(*) from (select (select t.iy from m t where t.id = s.id) x from m s) q group by x order by x;
--: x interval(458751), count int8
--| 1 year 2 mons | 1
--| ~ | 1
select distinct x from (select (select t.iy from m t where t.id = s.id) x from m s) q order by x;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select max(x) from (select (select t.iy from m t where t.id = s.id) x from m s) q;
--: max interval
--| 1 year 2 mons
select x from (select case when id = 1 then iy else null end x from m) q order by 1;
--: x interval
--| 1 year 2 mons
--| ~
select x from (select case when id = 1 then iy end x from m) q order by 1;
--: x interval
--| 1 year 2 mons
--| ~
select x from (select case when id = 1 then iy else iy end x from m) q group by x order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x from (select coalesce(iy, iy) x from m) q order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x from (select coalesce(iy, '1 year 2 mons') x from m) q order by 1;
--: x interval
--| 1 year 2 mons
--| 1 year 2 mons
select x from (select coalesce(iy, '1 year 2 mons'::interval year to month) x from m) q group by x order by 1;
--: x interval(458751)
--| 1 year 2 mons
select x from (select greatest(iy, iy) x from m) q order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x from (select nullif(iy, '1 year 2 mons') x from m) q order by 1;
--: x interval(458751)
--| ~
--| ~
select x from (select iy x from m union all select iy from m) q order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| 1 year 2 mons
--| ~
--| ~
select x from (select iy x from m union select iy from m) q order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x from (select iy x from m union all select null) q order by 1;
--: x interval
--| 1 year 2 mons
--| ~
--| ~
select x from (select iy x from m union all select '1 year 2 mons'::interval year to month) q group by x order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x from (select '1 year 2 mons'::interval year to month x from m) q order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| 1 year 2 mons
select x from (select '1 year 2 mons'::interval year to month x from m) q group by x order by 1;
--: x interval(458751)
--| 1 year 2 mons
select x from (select (array[iy, iy])[1] x from m) q order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select array[x] from (select iy x from m) q order by 1;
--: array _interval(458751)
--| {"1 year 2 mons"}
--| {NULL}
select iy from vm order by 1;
--: iy interval(458751)
--| 1 year 2 mons
--| ~
select iy, count(*) from vm group by 1 order by 1;
--: iy interval(458751), count int8
--| 1 year 2 mons | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vsiy limit 1);
--: x interval(458751)
--| 1 year 2 mons
select x from vsiy order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x, count(*) from vsiy group by x order by 1;
--: x interval(458751), count int8
--| 1 year 2 mons | 1
--| ~ | 1
select x from vciy order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select y from vciy order by 1;
--: y interval
--| 1 year 2 mons
--| ~
select distinct x from vciy order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x from vuiy order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| 1 year 2 mons
--| ~
--| ~
select x, count(*) from vuiy group by x order by 1;
--: x interval(458751), count int8
--| 1 year 2 mons | 2
--| ~ | 2
select q.x from m left join (select coalesce(iy, iy) x, id from m) q on q.id = m.id + 1 order by 1;
--: x interval(458751)
--| ~
--| ~
select q.x from m left join vciy q on q.id = m.id + 1 order by 1;
--: x interval(458751)
--| ~
--| ~
select q.x, count(*) from m left join vsiy q on q.id = m.id + 1 group by 1 order by 1;
--: x interval(458751), count int8
--| ~ | 2
with c as materialized (select (select t.iy from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
with c as (select (select t.iy from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select (select (select t.iy from m t where t.id = s.id)) x from m s order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select (select max(iy) from m);
--: max interval
--| 1 year 2 mons
select min(iy) from m;
--: min interval
--| 1 year 2 mons
select x from (select min(iy) x from m group by id) q group by x order by 1;
--: x interval
--| 1 year 2 mons
--| ~
select x from (select lag(iy) over (order by id) x from m) q order by 1;
--: x interval
--| 1 year 2 mons
--| ~
select lag(iy) over (order by id) from m order by 1;
--: lag interval
--| 1 year 2 mons
--| ~
select first_value(x) over (order by x) from (select (select t.iy from m t where t.id = s.id) x from m s) q order by 1;
--: first_value interval
--| 1 year 2 mons
--| 1 year 2 mons
select l.x from m, lateral (select m.iy as x) l order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select l.x from m, lateral (select (select m.iy) as x) l group by l.x order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x from (values ('1 year 2 mons'::interval year to month)) v(x);
--: x interval(458751)
--| 1 year 2 mons
select x from (values ('1 year 2 mons'::interval year to month), (null)) v(x) order by 1;
--: x interval
--| 1 year 2 mons
--| ~
select coalesce(x, x) from (select (select t.iy from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce interval(458751)
--| 1 year 2 mons
--| ~
select case when true then x end from (select (select t.iy from m t where t.id = s.id) x from m s) q order by 1;
--: case interval
--| 1 year 2 mons
--| ~
select x from (select (select t.iy from m t where t.id = s.id) x from m s) q union select iy from m order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select (select iy from m where id = 1);
--: iy interval(458751)
--| 1 year 2 mons
select (select iy from m where id = 1) as x from m group by 1 order by 1;
--: x interval(458751)
--| 1 year 2 mons
select (select x from (select iy x from m where id = 1) q) from m order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| 1 year 2 mons
select (select s.iy) x, count(*) from m s group by 1 order by 1;
--: x interval(458751), count int8
--| 1 year 2 mons | 1
--| ~ | 1
select exists (select 1 from m t where t.iy = s.iy) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.iy from m t where t.id = s.id), s.iy) from m s order by 1;
--: coalesce interval(458751)
--| 1 year 2 mons
--| ~
select array(select t.iy from m t where t.id = s.id) from m s order by s.id;
--: array _interval(458751)
--| {"1 year 2 mons"}
--| {NULL}
select x from (select (select t.iy from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select array[x] from (select (select t.iy from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _interval(458751)
--| {"1 year 2 mons"}
--| {NULL}
select coalesce(x, x) from (select (select t.iy from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce interval(458751)
--| 1 year 2 mons
--| ~
select l.x from m left join lateral (select t.iy as x from m t where t.iy = m.iy) l on true order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select (q).x from (select (select t.iy from m t where t.id = s.id) x from m s) q order by 1;
--: x interval(458751)
--| 1 year 2 mons
--| ~
select x from (select (select t.bi from m t where t.id = s.id) x from m s) q order by 1;
--: x bit(4)
--| 1010
--| ~
select x, count(*) from (select (select t.bi from m t where t.id = s.id) x from m s) q group by x order by x;
--: x bit(4), count int8
--| 1010 | 1
--| ~ | 1
select distinct x from (select (select t.bi from m t where t.id = s.id) x from m s) q order by x;
--: x bit(4)
--| 1010
--| ~
select max(x) from (select (select t.bi from m t where t.id = s.id) x from m s) q;
--! 42883 function max(bit) does not exist
select x from (select case when id = 1 then bi else null end x from m) q order by 1;
--: x bit
--| 1010
--| ~
select x from (select case when id = 1 then bi end x from m) q order by 1;
--: x bit
--| 1010
--| ~
select x from (select case when id = 1 then bi else bi end x from m) q group by x order by 1;
--: x bit(4)
--| 1010
--| ~
select x from (select coalesce(bi, bi) x from m) q order by 1;
--: x bit(4)
--| 1010
--| ~
select x from (select coalesce(bi, b'1010') x from m) q order by 1;
--: x bit
--| 1010
--| 1010
select x from (select coalesce(bi, b'1010'::bit(4)) x from m) q group by x order by 1;
--: x bit(4)
--| 1010
select x from (select greatest(bi, bi) x from m) q order by 1;
--: x bit(4)
--| 1010
--| ~
select x from (select nullif(bi, b'1010') x from m) q order by 1;
--: x bit(4)
--| ~
--| ~
select x from (select bi x from m union all select bi from m) q order by 1;
--: x bit(4)
--| 1010
--| 1010
--| ~
--| ~
select x from (select bi x from m union select bi from m) q order by 1;
--: x bit(4)
--| 1010
--| ~
select x from (select bi x from m union all select null) q order by 1;
--: x bit
--| 1010
--| ~
--| ~
select x from (select bi x from m union all select b'1010'::bit(4)) q group by x order by 1;
--: x bit(4)
--| 1010
--| ~
select x from (select b'1010'::bit(4) x from m) q order by 1;
--: x bit(4)
--| 1010
--| 1010
select x from (select b'1010'::bit(4) x from m) q group by x order by 1;
--: x bit(4)
--| 1010
select x from (select (array[bi, bi])[1] x from m) q order by 1;
--: x bit(4)
--| 1010
--| ~
select array[x] from (select bi x from m) q order by 1;
--: array _bit(4)
--| {1010}
--| {NULL}
select bi from vm order by 1;
--: bi bit(4)
--| 1010
--| ~
select bi, count(*) from vm group by 1 order by 1;
--: bi bit(4), count int8
--| 1010 | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vsbi limit 1);
--: x bit(4)
--| 1010
select x from vsbi order by 1;
--: x bit(4)
--| 1010
--| ~
select x, count(*) from vsbi group by x order by 1;
--: x bit(4), count int8
--| 1010 | 1
--| ~ | 1
select x from vcbi order by 1;
--: x bit(4)
--| 1010
--| ~
select y from vcbi order by 1;
--: y bit
--| 1010
--| ~
select distinct x from vcbi order by 1;
--: x bit(4)
--| 1010
--| ~
select x from vubi order by 1;
--: x bit(4)
--| 1010
--| 1010
--| ~
--| ~
select x, count(*) from vubi group by x order by 1;
--: x bit(4), count int8
--| 1010 | 2
--| ~ | 2
select q.x from m left join (select coalesce(bi, bi) x, id from m) q on q.id = m.id + 1 order by 1;
--: x bit(4)
--| ~
--| ~
select q.x from m left join vcbi q on q.id = m.id + 1 order by 1;
--: x bit(4)
--| ~
--| ~
select q.x, count(*) from m left join vsbi q on q.id = m.id + 1 group by 1 order by 1;
--: x bit(4), count int8
--| ~ | 2
with c as materialized (select (select t.bi from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x bit(4)
--| 1010
--| ~
with c as (select (select t.bi from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x bit(4)
--| 1010
--| ~
select (select (select t.bi from m t where t.id = s.id)) x from m s order by 1;
--: x bit(4)
--| 1010
--| ~
select (select max(bi) from m);
--! 42883 function max(bit) does not exist
select min(bi) from m;
--! 42883 function min(bit) does not exist
select x from (select min(bi) x from m group by id) q group by x order by 1;
--! 42883 function min(bit) does not exist
select x from (select lag(bi) over (order by id) x from m) q order by 1;
--: x bit
--| 1010
--| ~
select lag(bi) over (order by id) from m order by 1;
--: lag bit
--| 1010
--| ~
select first_value(x) over (order by x) from (select (select t.bi from m t where t.id = s.id) x from m s) q order by 1;
--: first_value bit
--| 1010
--| 1010
select l.x from m, lateral (select m.bi as x) l order by 1;
--: x bit(4)
--| 1010
--| ~
select l.x from m, lateral (select (select m.bi) as x) l group by l.x order by 1;
--: x bit(4)
--| 1010
--| ~
select x from (values (b'1010'::bit(4))) v(x);
--: x bit(4)
--| 1010
select x from (values (b'1010'::bit(4)), (null)) v(x) order by 1;
--: x bit
--| 1010
--| ~
select coalesce(x, x) from (select (select t.bi from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce bit(4)
--| 1010
--| ~
select case when true then x end from (select (select t.bi from m t where t.id = s.id) x from m s) q order by 1;
--: case bit
--| 1010
--| ~
select x from (select (select t.bi from m t where t.id = s.id) x from m s) q union select bi from m order by 1;
--: x bit(4)
--| 1010
--| ~
select (select bi from m where id = 1);
--: bi bit(4)
--| 1010
select (select bi from m where id = 1) as x from m group by 1 order by 1;
--: x bit(4)
--| 1010
select (select x from (select bi x from m where id = 1) q) from m order by 1;
--: x bit(4)
--| 1010
--| 1010
select (select s.bi) x, count(*) from m s group by 1 order by 1;
--: x bit(4), count int8
--| 1010 | 1
--| ~ | 1
select exists (select 1 from m t where t.bi = s.bi) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.bi from m t where t.id = s.id), s.bi) from m s order by 1;
--: coalesce bit(4)
--| 1010
--| ~
select array(select t.bi from m t where t.id = s.id) from m s order by s.id;
--: array _bit(4)
--| {1010}
--| {NULL}
select x from (select (select t.bi from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x bit(4)
--| 1010
--| ~
select array[x] from (select (select t.bi from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _bit(4)
--| {1010}
--| {NULL}
select coalesce(x, x) from (select (select t.bi from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce bit(4)
--| 1010
--| ~
select l.x from m left join lateral (select t.bi as x from m t where t.bi = m.bi) l on true order by 1;
--: x bit(4)
--| 1010
--| ~
select (q).x from (select (select t.bi from m t where t.id = s.id) x from m s) q order by 1;
--: x bit(4)
--| 1010
--| ~
select x from (select (select t.bv from m t where t.id = s.id) x from m s) q order by 1;
--: x varbit(6)
--| 101
--| ~
select x, count(*) from (select (select t.bv from m t where t.id = s.id) x from m s) q group by x order by x;
--: x varbit(6), count int8
--| 101 | 1
--| ~ | 1
select distinct x from (select (select t.bv from m t where t.id = s.id) x from m s) q order by x;
--: x varbit(6)
--| 101
--| ~
select max(x) from (select (select t.bv from m t where t.id = s.id) x from m s) q;
--! 42883 function max(bit varying) does not exist
select x from (select case when id = 1 then bv else null end x from m) q order by 1;
--: x varbit
--| 101
--| ~
select x from (select case when id = 1 then bv end x from m) q order by 1;
--: x varbit
--| 101
--| ~
select x from (select case when id = 1 then bv else bv end x from m) q group by x order by 1;
--: x varbit(6)
--| 101
--| ~
select x from (select coalesce(bv, bv) x from m) q order by 1;
--: x varbit(6)
--| 101
--| ~
select x from (select coalesce(bv, b'101') x from m) q order by 1;
--: x varbit
--| 101
--| 101
select x from (select coalesce(bv, b'101'::varbit(6)) x from m) q group by x order by 1;
--: x varbit(6)
--| 101
select x from (select greatest(bv, bv) x from m) q order by 1;
--: x varbit(6)
--| 101
--| ~
select x from (select nullif(bv, b'101') x from m) q order by 1;
--: x varbit(6)
--| ~
--| ~
select x from (select bv x from m union all select bv from m) q order by 1;
--: x varbit(6)
--| 101
--| 101
--| ~
--| ~
select x from (select bv x from m union select bv from m) q order by 1;
--: x varbit(6)
--| 101
--| ~
select x from (select bv x from m union all select null) q order by 1;
--: x varbit
--| 101
--| ~
--| ~
select x from (select bv x from m union all select b'101'::varbit(6)) q group by x order by 1;
--: x varbit(6)
--| 101
--| ~
select x from (select b'101'::varbit(6) x from m) q order by 1;
--: x varbit(6)
--| 101
--| 101
select x from (select b'101'::varbit(6) x from m) q group by x order by 1;
--: x varbit(6)
--| 101
select x from (select (array[bv, bv])[1] x from m) q order by 1;
--: x varbit(6)
--| 101
--| ~
select array[x] from (select bv x from m) q order by 1;
--: array _varbit(6)
--| {101}
--| {NULL}
select bv from vm order by 1;
--: bv varbit(6)
--| 101
--| ~
select bv, count(*) from vm group by 1 order by 1;
--: bv varbit(6), count int8
--| 101 | 1
--| ~ | 1
select x from vs order by 1;
--: x bpchar(7)
--| ab 
--| ~
select (select x from vsbv limit 1);
--: x varbit(6)
--| 101
select x from vsbv order by 1;
--: x varbit(6)
--| 101
--| ~
select x, count(*) from vsbv group by x order by 1;
--: x varbit(6), count int8
--| 101 | 1
--| ~ | 1
select x from vcbv order by 1;
--: x varbit(6)
--| 101
--| ~
select y from vcbv order by 1;
--: y varbit
--| 101
--| ~
select distinct x from vcbv order by 1;
--: x varbit(6)
--| 101
--| ~
select x from vubv order by 1;
--: x varbit(6)
--| 101
--| 101
--| ~
--| ~
select x, count(*) from vubv group by x order by 1;
--: x varbit(6), count int8
--| 101 | 2
--| ~ | 2
select q.x from m left join (select coalesce(bv, bv) x, id from m) q on q.id = m.id + 1 order by 1;
--: x varbit(6)
--| ~
--| ~
select q.x from m left join vcbv q on q.id = m.id + 1 order by 1;
--: x varbit(6)
--| ~
--| ~
select q.x, count(*) from m left join vsbv q on q.id = m.id + 1 group by 1 order by 1;
--: x varbit(6), count int8
--| ~ | 2
with c as materialized (select (select t.bv from m t where t.id = s.id) x from m s) select x from c group by x order by 1;
--: x varbit(6)
--| 101
--| ~
with c as (select (select t.bv from m t where t.id = s.id) x from m s) select x from c order by 1;
--: x varbit(6)
--| 101
--| ~
select (select (select t.bv from m t where t.id = s.id)) x from m s order by 1;
--: x varbit(6)
--| 101
--| ~
select (select max(bv) from m);
--! 42883 function max(bit varying) does not exist
select min(bv) from m;
--! 42883 function min(bit varying) does not exist
select x from (select min(bv) x from m group by id) q group by x order by 1;
--! 42883 function min(bit varying) does not exist
select x from (select lag(bv) over (order by id) x from m) q order by 1;
--: x varbit
--| 101
--| ~
select lag(bv) over (order by id) from m order by 1;
--: lag varbit
--| 101
--| ~
select first_value(x) over (order by x) from (select (select t.bv from m t where t.id = s.id) x from m s) q order by 1;
--: first_value varbit
--| 101
--| 101
select l.x from m, lateral (select m.bv as x) l order by 1;
--: x varbit(6)
--| 101
--| ~
select l.x from m, lateral (select (select m.bv) as x) l group by l.x order by 1;
--: x varbit(6)
--| 101
--| ~
select x from (values (b'101'::varbit(6))) v(x);
--: x varbit(6)
--| 101
select x from (values (b'101'::varbit(6)), (null)) v(x) order by 1;
--: x varbit
--| 101
--| ~
select coalesce(x, x) from (select (select t.bv from m t where t.id = s.id) x from m s) q order by 1;
--: coalesce varbit(6)
--| 101
--| ~
select case when true then x end from (select (select t.bv from m t where t.id = s.id) x from m s) q order by 1;
--: case varbit
--| 101
--| ~
select x from (select (select t.bv from m t where t.id = s.id) x from m s) q union select bv from m order by 1;
--: x varbit(6)
--| 101
--| ~
select (select bv from m where id = 1);
--: bv varbit(6)
--| 101
select (select bv from m where id = 1) as x from m group by 1 order by 1;
--: x varbit(6)
--| 101
select (select x from (select bv x from m where id = 1) q) from m order by 1;
--: x varbit(6)
--| 101
--| 101
select (select s.bv) x, count(*) from m s group by 1 order by 1;
--: x varbit(6), count int8
--| 101 | 1
--| ~ | 1
select exists (select 1 from m t where t.bv = s.bv) from m s order by 1;
--: exists bool
--| f
--| t
select coalesce((select t.bv from m t where t.id = s.id), s.bv) from m s order by 1;
--: coalesce varbit(6)
--| 101
--| ~
select array(select t.bv from m t where t.id = s.id) from m s order by s.id;
--: array _varbit(6)
--| {101}
--| {NULL}
select x from (select (select t.bv from m t where t.id = s.id) x from m s offset 0) q group by x having count(*) > 0 order by 1;
--: x varbit(6)
--| 101
--| ~
select array[x] from (select (select t.bv from m t where t.id = s.id) x from m s) q group by x order by 1;
--: array _varbit(6)
--| {101}
--| {NULL}
select coalesce(x, x) from (select (select t.bv from m t where t.id = s.id) x from m s) q group by x order by 1;
--: coalesce varbit(6)
--| 101
--| ~
select l.x from m left join lateral (select t.bv as x from m t where t.bv = m.bv) l on true order by 1;
--: x varbit(6)
--| 101
--| ~
select (q).x from (select (select t.bv from m t where t.id = s.id) x from m s) q order by 1;
--: x varbit(6)
--| 101
--| ~
