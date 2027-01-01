-- The tables of tools/probes/pg_random_queries.py, and queries it found answered
-- wrongly, cut down.
create type mood as enum ('sad', 'ok', 'happy');
create domain small as int check (value > -1000);
create table t1 (id int primary key, a int, b text, n numeric(8,2), f boolean, d date, ts timestamp, tz timestamptz, ch char(5), m mood, dm small, arr int[], j jsonb, iv interval, k bigint, r float8);
insert into t1 select i, nullif(i % 4, 3), nullif(chr(97 + i % 5), 'e'), nullif(i * 1.25, 5), nullif(i % 3, 2) = 1, date '2024-03-08' + i, timestamp '2024-03-09 20:00' + i * interval '3 hours', timestamptz '2024-03-10 01:00+00' + i * interval '3 hours', nullif('x' || i % 3, 'x1'), (array['sad', 'ok', 'happy', null]::mood[])[1 + i % 4], nullif(i % 5, 4), array[i, null, i % 3], case when i % 4 <> 0 then jsonb_build_object('a', i % 3, 'b', array[i]) end, make_interval(days => i % 3, hours => i), i * 10, i / 2.0 from generate_series(1, 9) i;
create table t2 (id int, a int, b text, d date, tz timestamptz, n numeric, ch char(5), k bigint, f boolean);
insert into t2 select nullif(i, 6), nullif(i % 3, 1), nullif(chr(97 + i % 4), 'a'), date '2024-03-09' + i % 3, timestamptz '2024-03-10 04:00+00' + i * interval '1 hour', nullif(i * 0.5, 2), 'x' || i % 2, nullif(i * 10, 30), i % 2 = 0 from generate_series(0, 7) i;
create table t3 (id int unique, a int not null, b text default 'z', m mood, arr int[], j jsonb, iv interval, ts timestamp, r float8, dm small);
insert into t3 select i * 2, i % 2, nullif('c' || i % 2, 'c0'), (array['sad', 'happy']::mood[])[1 + i % 2], array[i % 2, 2], jsonb_build_array(i, null), make_interval(hours => 24 * i), timestamp '2024-03-10' + i * interval '12 hours', i / 4.0, i from generate_series(0, 5) i;
create table e0 (id int, a int, b text, d date);
create table part (id int not null, a int, b text, d date) partition by range (id);
create table part_lo partition of part for values from (minvalue) to (4);
create table part_hi partition of part for values from (4) to (maxvalue);
insert into part select i, nullif(i % 3, 0), nullif(chr(97 + i % 3), 'b'), date '2024-03-10' + i from generate_series(1, 7) i;
create table par (id int, a int, b text);
create table chi (d date) inherits (par);
insert into par values (1, 1, 'a'), (2, null, 'b');
insert into chi values (3, 2, 'c', '2024-03-10'), (4, null, null, null);
create table t4 (id int, a int, b varchar(4), c varchar(7), n numeric(6,3), ts timestamp(0), tz timestamptz(1), iv interval hour to minute, tm time(0), bt bit(4), vb varbit(6), ch char(3));
insert into t4 select nullif(i, 2), i % 3, nullif(chr(97 + i % 4), 'c'), 'v' || i % 2, i * 1.125, timestamp '2024-03-10 01:30' + i * interval '45 minutes', timestamptz '2024-03-10 06:00+00' + i * interval '30 minutes', make_interval(hours => i * 9), time '23:10' + i * interval '30 minutes', (i % 5)::bit(4), nullif((i % 4)::bit(4), '0010')::varbit, 'x' || i % 3 from generate_series(0, 6) i;
create view v_plain as select id, a + 1 as a, upper(b) as b, d from t1 where id > 1;
create view v_const as select id, 7 as a, 'k'::text as b, coalesce(f, true) as f from t2;
create view v_agg as select a, count(*) as k, sum(n) as n, max(b) as b from t1 group by a;
create view v_outer as select t2.id, t1.b, t1.a, coalesce(t1.a, -1) as x, t1.tz from t2 left join t1 on t1.id = t2.id;
create view v_union as select id, b from t1 union all select id, b from t3;
create view v_sub as select id, (select max(t2.b) from t2 where t2.a = t1.a) as b, a from t1;
create view v_dist as select distinct a, f from t1;
create view v_nest as select p.id, p.a, v.b from v_plain p join v_outer v on v.id = p.id where p.a is not null;
create view v_mod as select id, coalesce(b, 'q'::varchar(4)) as b, n, tz, iv, bt, (select max(x.a) from t2 x where x.id = t4.id) as a, ch from t4;
create index t1_a on t1 (a);
create index t1_lb on t1 (lower(b));
create index t1_tz on t1 (tz);
create index t2_a on t2 (a, id);
create index t2_b on t2 (b) where b is not null;
create index t2_d on t2 (d);
create index t3_a on t3 (a);
create index part_a on part (a);
select max(y.a) as d, min(w.a) as y from t2 y left join v_plain w using (a);
--: d int4, y int4
--| 2 | 2
select max(y.a) as d from t2 y left join v_plain w using (a);
--: d int4
--| 2
select max(y.a) as d, min(w.a) as y from t2 y left join t1 w using (a);
--: d int4, y int4
--| 2 | 0
select y.a as d, w.a as y from t2 y left join t1 w using (a) order by 1, 2;
--: d int4, y int4
--| 0 | 0
--| 0 | 0
--| 0 | 0
--| 0 | 0
--| 0 | 0
--| 0 | 0
--| 2 | 2
--| 2 | 2
--| 2 | 2
--| 2 | 2
--| ~ | ~
--| ~ | ~
--| ~ | ~
select max(y.a) as d, min(w.a) as y from t2 y left join t1 w using (a) join (values (1, 'a')) v (i, t) on w.a = v.i;
--: d int4, y int4
--| ~ | ~
select min(y.b), max(y.a) as d, min(w.a) as y from t2 y left join v_plain w using (a) where extract(hour from y.tz)::int not in (select 1 where y.f);
--: min text, d int4, y int4
--| b | 2 | 2
select count(*) from t2 y left join v_plain w using (a) where y.id not in (select 1 where y.f);
--: count int8
--| 9
select max(y.a) from t2 y left join v_plain w using (a) where y.id not in (select 1 where y.f);
--: max int4
--| 2
select a as c, count(*) from (select f as c, b as y, 1 as a from t2) s join t2 using (a) group by a;
--: c int4, count int8
select a as c, max(s.y) as x from (select f as c, b as y, 1 as a from t2) s join t2 using (a) where c group by t2.n, a having bool_and(f) order by 1, 2;
--: c int4, x text
select a as c, max(s.y) as x from (select f as c, b as y, id as a from t2) s join t2 using (a) group by a having bool_and(f) order by 1, 2;
--: c int4, x text
select a as c, max(s.y) as x from (select f as c, b as y, id as a from t2) s join t2 using (a) where c group by a order by 1, 2;
--: c int4, x text
--| 0 | ~
--| 2 | c
select g::text as a from t1 left join generate_series(1, 2) g (i) on true order by 1;
--: a text
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
select g as a from t1 left join generate_series(1, 2) g (i) on true order by 1;
--: a int4
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
select count(*) from t1 left join generate_series(1, 2) w (i) on (t1.dm = w.i and (w is null));
--: count int8
--| 9
select t1.a as b, dm as d from t1, lateral (select to_char(q.c, 'YYYY-MM') as b, t1.a as k from (select distinct d as c from t2) q order by t1.dm + 0, 1 limit 3) s order by 1, 2;
--: b int4, d int4
--| 0 | 3
--| 0 | 3
--| 0 | 3
--| 0 | ~
--| 0 | ~
--| 0 | ~
--| 1 | 0
--| 1 | 0
--| 1 | 0
--| 1 | 1
--| 1 | 1
--| 1 | 1
--| 1 | ~
--| 1 | ~
--| 1 | ~
--| 2 | 1
--| 2 | 1
--| 2 | 1
--| 2 | 2
--| 2 | 2
--| 2 | 2
--| ~ | 2
--| ~ | 2
--| ~ | 2
--| ~ | 3
--| ~ | 3
--| ~ | 3
select t1.a as b from (select s.* from t1 s where d = '2024-03-12'::date) t1, lateral (select 1 as b, t1.a as k from (select distinct d as x from v_nest x where t1.f) q) s order by 1;
--: b int4
--| 0
select t1.a as b from t1, lateral (select 1 as b, t1.a as k from (select distinct d as x from v_nest x where t1.f) q) s order by 1;
--: b int4
--| 0
--| 1
--| ~
select t1.a as b from t1, lateral (select 1 as b, x from (select distinct d as x from (values (1, 'a')) t2 (i, t)) q) s order by 1;
--: b int4
--| 0
--| 0
--| 1
--| 1
--| 1
--| 2
--| 2
--| ~
--| ~
select t2.b as c from t2 join lateral (select f as x, (d < '2024-03-10'::date) as c from (select id as c from t1 s) y) x on true where x.x order by 1;
--: c text
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
select t2.b as c from t2 join lateral (select q.c as a from (select f as x, (d < '2024-03-10'::date) as c from (select id as c from t1 s) y) q where q.x) x on true order by 1;
--: c text
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
select x.a from (select * from t3) x (y) order by 1;
--: a int4
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
select x.y from (select * from t3) x (y) order by 1;
--: y int4
--| 0
--| 2
--| 4
--| 6
--| 8
--| 10
select x.a from (select * from t3) x (y) left join v_agg w on x.a = w.a order by 1;
--: a int4
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
select x.a from (select * from t3 where true) x (y) left join v_agg w on x.a = w.a order by 1;
--: a int4
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
select x.id from (select * from (select t2.a as c, t2.id as b from t3 t2) t2) x (y, id) join t1 on x.id = t1.id order by 1;
--: id int4
--| 2
--| 4
--| 6
--| 8
select t2.y as d from (select * from (select null::interval as k, b as c from t2) s) t2 (c, y) right join t1 y on t2.y = y.b order by 1;
--: d text
--| b
--| b
--| b
--| b
--| c
--| c
--| c
--| c
--| d
--| d
--| d
--| d
--| ~
--| ~
--| ~
select t2.y as d from (select * from (select null::interval as k, b as c from t2) s) t2 (c, y) right join t1 y on t2.y = y.b left join lateral (select (max(t2.b) over () || b) as y from t2) q on true order by 1;
--: d text
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
select t2.y as d from (select b as c from t2) t2 (y) left join lateral (select t2.b as y from t2) q on true order by 1;
--: d text
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| b
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| c
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
select t2.y as d, q.y from (select b as c from t2) t2 (y) left join lateral (select max(t2.b) over () as y from t2) q on true order by 1;
--: d text, y text
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| b | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| c | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| d | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
--| ~ | d
select x.ch from (select * from t2) x (b) full join (select 'a'::text as x) q on x.ch = q.x order by 1;
--: ch bpchar(9)
--| x0   
--| x0   
--| x0   
--| x0   
--| x1   
--| x1   
--| x1   
--| x1   
--| ~
select x.a from (select * from t3) x (y) left join v_agg w on x.a = w.a order by 0 + 0, 1 limit 3;
--: a int4
--| 0
--| 0
--| 0
select (dm)::text as x, x.ts from (select * from t3 where true) x (y) left join v_agg w on x.a = w.a order by 1, 2;
--: x text, ts timestamp
--| 0 | 2024-03-10 00:00:00
--| 1 | 2024-03-10 12:00:00
--| 2 | 2024-03-11 00:00:00
--| 3 | 2024-03-11 12:00:00
--| 4 | 2024-03-12 00:00:00
--| 5 | 2024-03-12 12:00:00
(select (dm)::text as x from (select * from t3 where true) x (y) left join v_agg w on x.a = w.a limit 1) except (select b from t1);
--: x text
--| 0
select coalesce(x.id, 0) as x from (select 1 as id) w left join (select * from (select t2.a as c, null::int as d, null::date as id from t3 t2) t2) x (y, id, a) on w.id = x.y and x.a is null order by 1;
--: x int4
--| 0
--| 0
--| 0
select x.a from (select * from t3) x (y) left join t1 w on x.a = w.a order by 1;
--: a int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
select x.a from (select * from t3) x (y) join t1 w on x.a = w.a order by 1;
--: a int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
select x.a from (select * from t3) x (y) , t1 w where x.a = w.a order by 1;
--: a int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
select w.a from (select * from t3) x (y) join t1 w on x.a = w.a order by 1;
--: a int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
select t1.a as b from t1, lateral (select d from v_nest x where t1.f) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| ~
--| ~
--| ~
select t1.a as b from t1, lateral (select d from v_nest x where x.id > t1.a) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 2
--| 2
--| 2
--| 2
select t1.a as b from t1, lateral (select distinct d from v_nest x where t1.f) s order by 1;
--: b int4
--| 0
--| 1
--| ~
select t1.a as b from t1, lateral (select distinct d from v_plain x where t1.f) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
select t1.a as b from t1, lateral (select 1 as b from (select d as x from v_nest x where t1.f) q) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| ~
--| ~
--| ~
select t1.a as b from t1, lateral (select 1 as b from (select distinct d as x from v_nest x where t1.f) q) s order by 1;
--: b int4
--| 0
--| 1
--| ~
select t1.a as b from t1, lateral (select 1 as b from (select distinct d as x from v_plain x where t1.f) q) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
--| ~
select t1.a as b from t1, lateral (select 1 as b from (select distinct d as x from t2 x where t1.f) q) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| ~
--| ~
--| ~
select t1.a as b from t1, lateral (select d from (select p.id from t2 p) x where x.id > t1.a) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
select t1.a as b from t1, lateral (select d from (select p.id from v_plain p) x where x.id > t1.a) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
select t1.a as b from t1, lateral (select d from (select p.id from v_plain p where p.a is not null) x where x.id > t1.a) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
select t1.a as b from t1, lateral (select d from (select p.id from v_plain p join v_outer v on v.id = p.id) x where x.id > t1.a) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
select t1.a as b from t1, lateral (select d from (select p.id from t2 p join t3 v on v.id = p.id) x where x.id > t1.a) s order by 1;
--: b int4
--| 0
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 2
--| 2
select t1.a as b, s.d from t1, lateral (select d from v_outer x where x.id > t1.a) s order by 1, 2;
--: b int4, d date
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 1 | 2024-03-09
--| 1 | 2024-03-09
--| 1 | 2024-03-09
--| 1 | 2024-03-09
--| 1 | 2024-03-09
--| 1 | 2024-03-13
--| 1 | 2024-03-13
--| 1 | 2024-03-13
--| 1 | 2024-03-13
--| 1 | 2024-03-13
--| 1 | 2024-03-17
--| 1 | 2024-03-17
--| 1 | 2024-03-17
--| 1 | 2024-03-17
--| 1 | 2024-03-17
--| 2 | 2024-03-10
--| 2 | 2024-03-10
--| 2 | 2024-03-10
--| 2 | 2024-03-10
--| 2 | 2024-03-14
--| 2 | 2024-03-14
--| 2 | 2024-03-14
--| 2 | 2024-03-14
select t1.a as b, s.d from t1, lateral (select d from v_const x where x.id > t1.a) s order by 1, 2;
--: b int4, d date
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-12
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 0 | 2024-03-16
--| 1 | 2024-03-09
--| 1 | 2024-03-09
--| 1 | 2024-03-09
--| 1 | 2024-03-09
--| 1 | 2024-03-09
--| 1 | 2024-03-13
--| 1 | 2024-03-13
--| 1 | 2024-03-13
--| 1 | 2024-03-13
--| 1 | 2024-03-13
--| 1 | 2024-03-17
--| 1 | 2024-03-17
--| 1 | 2024-03-17
--| 1 | 2024-03-17
--| 1 | 2024-03-17
--| 2 | 2024-03-10
--| 2 | 2024-03-10
--| 2 | 2024-03-10
--| 2 | 2024-03-10
--| 2 | 2024-03-14
--| 2 | 2024-03-14
--| 2 | 2024-03-14
--| 2 | 2024-03-14
select count(*) from t2, par t1 join lateral (select t1.b as a where f) s on true;
--: count int8
--| 16
select count(*) from t2, par t1 join lateral (select t1.b as a where t2.f) s on true;
--: count int8
--| 16
select count(*) from t2, par t1 join lateral (select t1.b as a from par where t2.f) s on true;
--: count int8
--| 64
select count(*) from t2, par t1 join lateral (select distinct t1.b as a from par where f) s on true;
--: count int8
--| 16
select count(*) from t2 cross join (par t1 join lateral (select t1.b as a from par where t2.f) s on true);
--: count int8
--| 64
select count(*) from t2, par t1 left join lateral (select t2.id as a) s on true;
--: count int8
--| 32
select count(s.a), sum(s.a) from t2, par t1 left join lateral (select t2.id as a) s on true;
--: count int8, sum int8
--| 28 | 88
select count(s.a), sum(s.a) from t2, par t1 left join lateral (select t2.id as a) s on s.a = t1.id;
--: count int8, sum int8
--| 4 | 10
select count(s), sum(s) from t2, par t1 left join generate_series(1, t2.id) s on s = t1.id;
--: count int8, sum int8
--| 18 | 40
select count(s), sum(s) from t2, par t1 join generate_series(1, t2.id) s on s = t1.id;
--: count int8, sum int8
--| 18 | 40
select count(s), sum(s) from t2, par t1 cross join generate_series(1, t2.id) s;
--: count int8, sum int8
--| 88 | 252
select count(s), sum(s) from t2, lateral (select t2.id as x) t1 cross join generate_series(1, t2.id) s;
--: count int8, sum int8
--| 22 | 63
select count(s), sum(s) from t2, lateral (select t2.id as x) t1 cross join lateral (select t2.id + t1.x + par.id as s from par) s;
--: count int8, sum int8
--| 28 | 246
select count(s.a), sum(s.a) from t1 x, t2, par t1 left join lateral (select t2.id + x.id as a) s on s.a = t1.id;
--: count int8, sum int8
--| 10 | 30
with c1 as (delete from t1 where f returning id) select distinct on (c) id as c, 'a' as a from t1 y order by 1, 2;
--: c int4, a text
--| 1 | a
--| 2 | a
--| 3 | a
--| 4 | a
--| 5 | a
--| 6 | a
--| 7 | a
--| 8 | a
--| 9 | a
with c1 as (delete from t1 where f returning id) select id from t1 order by 1;
--: id int4
--| 2
--| 3
--| 5
--| 6
--| 8
--| 9
with c1 as (delete from t1 where f returning id) select distinct id from t1 order by 1;
--: id int4
--| 2
--| 3
--| 5
--| 6
--| 8
--| 9
with c1 as (delete from t1 where f returning id) select count(*) from t1;
--: count int8
--| 6
with c1 as (delete from t1 where f returning id) select count(distinct id) from t1;
--: count int8
--| 6
with c1 as (delete from t1 where f returning id) select count(distinct t1.id), count(c1.id) from t1 full join c1 on true;
--: count int8, count int8
--| 6 | 0
with c1 as (delete from t1 where f returning id) select t1.id, c1.id from t1 left join c1 on t1.id = c1.id order by 1;
--: id int4, id int4
--| 2 | ~
--| 3 | ~
--| 5 | ~
--| 6 | ~
--| 8 | ~
--| 9 | ~
with c1 as (delete from t1 where f returning id) select (select count(*) from t1), (select count(*) from c1);
--: count int8, count int8
--| 6 | 0
with c1 as (delete from t1 where f returning id) select id, sum(id) over (order by id) from t1 order by 1;
--: id int4, sum int8
--| 2 | 2
--| 3 | 5
--| 5 | 10
--| 6 | 16
--| 8 | 24
--| 9 | 33
with c1 as (delete from t1 where f returning id) select id from t1 union all select id from c1 order by 1;
--: id int4
--| 2
--| 3
--| 5
--| 6
--| 8
--| 9
with c1 as (delete from t1 where f returning id) select id from (select id from t1 limit 20) x order by 1;
--: id int4
--| 2
--| 3
--| 5
--| 6
--| 8
--| 9
with c1 as (delete from t1 where f returning id) select t2.id from t2 where exists (select 1 from t1 where t1.id = t2.id) order by 1;
--: id int4
--| 2
--| 3
--| 5
with c1 as (delete from t1 where f returning id) select t2.id from t2 where id in (select id from t1) order by 1;
--: id int4
--| 2
--| 3
--| 5
with c1 as (delete from t1 where f returning id) select a, count(*) from t1 group by a order by 1;
--: a int4, count int8
--| 0 | 1
--| 1 | 2
--| 2 | 2
--| ~ | 1
with c1 as (insert into e0 (id) select 1 from t2 returning id) (with t2 as (select 1 as x, 7 as id from t3) select 1 as a from t2) union all (with t2 as (select 8 as a) select a from t2);
--: a int4
--| 1
--| 1
--| 1
--| 1
--| 1
--| 1
--| 8
with c1 as (insert into e0 (id) select 1 from t2 returning id) select count(*) from (with t2 as (select 1 as x) select * from t2) q;
--: count int8
--| 1
with c1 as (update t2 set a = 1 where f returning a, b) select count(distinct t2.a)::int as x, max(y.b) as a from c1 y full join t2 on true order by 1, 2;
--: x int4, a text
--| 2 | c
with c1 as (update t2 set a = 1 where f returning a, b) select count(distinct t2.a)::int as x from t2;
--: x int4
--| 3
select (select max(m) from t1) as y from e0;
--: y mood
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
select (select max(m) from t1) as y from t2 order by 1;
--: y mood
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
select (select m from t1 order by 1 limit 1) as y from t2 order by 1;
--: y mood
--| sad
--| sad
--| sad
--| sad
--| sad
--| sad
--| sad
--| sad
select coalesce(m, m) as b from t1 order by 1;
--: b mood
--| sad
--| ok
--| ok
--| happy
--| happy
--| ~
select coalesce(m, 'ok') as b from t1 order by 1;
--: b mood
--| sad
--| ok
--| ok
--| ok
--| happy
--| happy
select (case when id > 1 then m end) as b from t1 order by 1;
--: b mood
--| sad
--| ok
--| ok
--| happy
--| happy
--| ~
select (case when id > 1 then m end) < 'ok' as b from t1 order by 1;
--: b bool
--| f
--| f
--| f
--| f
--| t
--| ~
select max(coalesce(m, 'ok')) from t1;
--: max mood
--| happy
select id from t1 order by coalesce(m, 'ok'), id;
--: id int4
--| 8
--| 3
--| 5
--| 9
--| 2
--| 6
select greatest(m, 'ok') from t1 order by 1;
--: greatest mood
--| ok
--| ok
--| ok
--| ok
--| happy
--| happy
select nullif(m, 'ok') from t1 order by 1;
--: nullif mood
--| sad
--| happy
--| happy
--| ~
--| ~
--| ~
select distinct coalesce(m, 'ok') as m from t1 order by 1;
--: m mood
--| sad
--| ok
--| happy
select (array[m, 'ok'])[1] from t1 order by 1;
--: array mood
--| sad
--| ok
--| ok
--| happy
--| happy
--| ~
select rank() over (order by coalesce(m, 'ok')) from t1 order by 1;
--: rank int8
--| 1
--| 2
--| 2
--| 2
--| 5
--| 5
select distinct null::int as x, a from t2 order by 1, 2;
--: x int4, a int4
--| ~ | 0
--| ~ | 1
--| ~ | 2
--| ~ | ~
select distinct 0 as x, a from t2 order by 1, 2;
--: x int4, a int4
--| 0 | 0
--| 0 | 1
--| 0 | 2
--| 0 | ~
select null::int as x, a from t2 order by 1, 2;
--: x int4, a int4
--| ~ | 0
--| ~ | 1
--| ~ | 1
--| ~ | 1
--| ~ | 1
--| ~ | 2
--| ~ | ~
--| ~ | ~
select distinct null::int as id, s.id as a, q.id as d from t2 q full join part s on true order by 1, 2, 3;
--: id int4, a int4, d int4
--| ~ | 1 | 0
--| ~ | 1 | 1
--| ~ | 1 | 2
--| ~ | 1 | 3
--| ~ | 1 | 4
--| ~ | 1 | 5
--| ~ | 1 | 7
--| ~ | 1 | ~
--| ~ | 2 | 0
--| ~ | 2 | 1
--| ~ | 2 | 2
--| ~ | 2 | 3
--| ~ | 2 | 4
--| ~ | 2 | 5
--| ~ | 2 | 7
--| ~ | 2 | ~
--| ~ | 3 | 0
--| ~ | 3 | 1
--| ~ | 3 | 2
--| ~ | 3 | 3
--| ~ | 3 | 4
--| ~ | 3 | 5
--| ~ | 3 | 7
--| ~ | 3 | ~
--| ~ | 4 | 0
--| ~ | 4 | 1
--| ~ | 4 | 2
--| ~ | 4 | 3
--| ~ | 4 | 4
--| ~ | 4 | 5
--| ~ | 4 | 7
--| ~ | 4 | ~
--| ~ | 5 | 0
--| ~ | 5 | 1
--| ~ | 5 | 2
--| ~ | 5 | 3
--| ~ | 5 | 4
--| ~ | 5 | 5
--| ~ | 5 | 7
--| ~ | 5 | ~
--| ~ | 6 | 0
--| ~ | 6 | 1
--| ~ | 6 | 2
--| ~ | 6 | 3
--| ~ | 6 | 4
--| ~ | 6 | 5
--| ~ | 6 | 7
--| ~ | 6 | ~
--| ~ | 7 | 0
--| ~ | 7 | 1
--| ~ | 7 | 2
--| ~ | 7 | 3
--| ~ | 7 | 4
--| ~ | 7 | 5
--| ~ | 7 | 7
--| ~ | 7 | ~
select (case when f then max(id) over (partition by b) end) as x from t2 order by 1;
--: x int4
--| 2
--| 2
--| 4
--| 4
--| ~
--| ~
--| ~
--| ~
select round(avg(dm) over (partition by b)) as x from t1 order by 1;
--: x numeric
--| 0
--| 1
--| 2
--| 3
--| 3
--| ~
select round(avg(dm) over (partition by b)) + 1 as x, id from t1 order by 1 desc, 2;
--: x numeric, id int4
--| ~ | 9
--| 4 | 3
--| 4 | 8
--| 3 | 2
--| 2 | 6
--| 1 | 5
select id from t1 order by max(id) over (partition by b) + 1, id;
--: id int4
--| 2
--| 5
--| 6
--| 3
--| 8
--| 9
select t1.id, y.d from t1 cross join lateral (select t1.b as d from t2 t1) y order by 1, 2;
--: id int4, d text
--| 2 | b
--| 2 | b
--| 2 | c
--| 2 | c
--| 2 | d
--| 2 | d
--| 2 | ~
--| 2 | ~
--| 3 | b
--| 3 | b
--| 3 | c
--| 3 | c
--| 3 | d
--| 3 | d
--| 3 | ~
--| 3 | ~
--| 5 | b
--| 5 | b
--| 5 | c
--| 5 | c
--| 5 | d
--| 5 | d
--| 5 | ~
--| 5 | ~
--| 6 | b
--| 6 | b
--| 6 | c
--| 6 | c
--| 6 | d
--| 6 | d
--| 6 | ~
--| 6 | ~
--| 8 | b
--| 8 | b
--| 8 | c
--| 8 | c
--| 8 | d
--| 8 | d
--| 8 | ~
--| 8 | ~
--| 9 | b
--| 9 | b
--| 9 | c
--| 9 | c
--| 9 | d
--| 9 | d
--| 9 | ~
--| 9 | ~
select t1.id, y.d from t1, lateral (select t1.b as d from t2 t1 where t1.id = 1) y order by 1, 2;
--: id int4, d text
--| 2 | b
--| 3 | b
--| 5 | b
--| 6 | b
--| 8 | b
--| 9 | b
select t1.id, y.d from t1, lateral (select x.b as d from t2 x where t1.f) y order by 1, 2;
--: id int4, d text
select t1.id, y.d from t1, lateral (select x.b as d from t3 x where f) y order by 1, 2;
--: id int4, d text
select t1.id, y.d from t1, lateral (select distinct x.b as d from par x where f) y order by 1, 2;
--: id int4, d text
select t1.id from t1, lateral (select from t3 where t1.f) y order by 1;
--: id int4
select t1.id from t1, lateral (select from t3 where f) y order by 1;
--: id int4
select t1.id from t1, lateral (select from t3) y order by 1;
--: id int4
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 3
--| 3
--| 3
--| 3
--| 3
--| 3
--| 5
--| 5
--| 5
--| 5
--| 5
--| 5
--| 6
--| 6
--| 6
--| 6
--| 6
--| 6
--| 8
--| 8
--| 8
--| 8
--| 8
--| 8
--| 9
--| 9
--| 9
--| 9
--| 9
--| 9
select t1.id from t1, lateral (select from t3 left join t2 t1 on t1.id = t3.a) y order by 1;
--: id int4
--| 2
--| 2
--| 2
--| 2
--| 2
--| 2
--| 3
--| 3
--| 3
--| 3
--| 3
--| 3
--| 5
--| 5
--| 5
--| 5
--| 5
--| 5
--| 6
--| 6
--| 6
--| 6
--| 6
--| 6
--| 8
--| 8
--| 8
--| 8
--| 8
--| 8
--| 9
--| 9
--| 9
--| 9
--| 9
--| 9
select count(*) from t1 join lateral ((select t1.b as k, 1 as c, f as id from t1) union (select x.b as c, 1 as a, f as y from chi x)) s on true;
--: count int8
--| 42
select t2.b, s.n from t2 left join lateral (select n from t1 x where t2.f) s on true order by 1, 2;
--: b text, n numeric(524294)
--| b | ~
--| b | ~
--| c | 2.50
--| c | 2.50
--| c | 3.75
--| c | 3.75
--| c | 6.25
--| c | 6.25
--| c | 7.50
--| c | 7.50
--| c | 10.00
--| c | 10.00
--| c | 11.25
--| c | 11.25
--| d | ~
--| d | ~
--| ~ | 2.50
--| ~ | 2.50
--| ~ | 3.75
--| ~ | 3.75
--| ~ | 6.25
--| ~ | 6.25
--| ~ | 7.50
--| ~ | 7.50
--| ~ | 10.00
--| ~ | 10.00
--| ~ | 11.25
--| ~ | 11.25
select t2.b, t2.n from t2 left join lateral (select b as d from (select from t1 x where t2.f) q) s on t2.f order by 1, 2;
--: b text, n numeric
--| b | 0.5
--| b | 2.5
--| c | 1.0
--| c | 1.0
--| c | 1.0
--| c | 1.0
--| c | 1.0
--| c | 1.0
--| c | 3.0
--| c | 3.0
--| c | 3.0
--| c | 3.0
--| c | 3.0
--| c | 3.0
--| d | 1.5
--| d | 3.5
--| ~ | 0.0
--| ~ | 0.0
--| ~ | 0.0
--| ~ | 0.0
--| ~ | 0.0
--| ~ | 0.0
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
select (select tz from t2 order by 1 limit 1) as a from t3;
--: a timestamptz
--| 2024-03-10 04:00:00+00
--| 2024-03-10 04:00:00+00
--| 2024-03-10 04:00:00+00
--| 2024-03-10 04:00:00+00
--| 2024-03-10 04:00:00+00
--| 2024-03-10 04:00:00+00
select (select tz from t2 s order by 1 limit 1) as a;
--: a timestamptz
--| 2024-03-10 04:00:00+00
select distinct (select tz from t2 s order by 1 limit 1) as a from t3;
--: a timestamptz
--| 2024-03-10 04:00:00+00
select distinct 1 as d, (select tz as c from t2 s order by 1 limit 1) as a from t3;
--: d int4, a timestamptz
--| 1 | 2024-03-10 04:00:00+00
select distinct 1 as d, (select id as c from t1 s order by 1 desc limit 1) as a from t3;
--: d int4, a int4
--| 1 | 9
select x as c, max(x) over (partition by q.c) as k, a as x from (select 7 as c, 'z' as x, a from t1) q;
--: c text, k text, x int4
--| z | z | 2
--| z | z | ~
--| z | z | 1
--| z | z | 2
--| z | z | 0
--| z | z | 1
select b as c, max(b) over (partition by a) as k, a as b from t1 order by 2, 3;
--: c text, k text, b int4
--| a | a | 1
--| ~ | a | 1
--| c | c | 2
--| b | c | 2
--| d | d | 0
--| d | d | ~
select max((select min(w.a) from t1)) from t1 w;
--! 42803 aggregate function calls cannot be nested
select '2024-03-10 00:00:00'::timestamptz + interval '1 day', '2024-03-10 00:00:00'::timestamptz + '1 day'::interval from t2 where id = 1;
--: ?column? timestamptz, ?column? timestamptz
--| 2024-03-11 00:00:00+00 | 2024-03-11 00:00:00+00
select tz + '1 day'::interval, ts + interval '24:00:00', tz + interval '24:00:00' from t1 where id = 1;
--: ?column? timestamptz, ?column? timestamp, ?column? timestamptz
select interval '1 day' + '2024-03-10 00:00:00'::timestamptz, '2024-03-11 00:00:00'::timestamptz - interval '1 day';
--: ?column? timestamptz, ?column? timestamptz
--| 2024-03-11 00:00:00+00 | 2024-03-10 00:00:00+00
select (select tz from t2 s order by tz limit 1) as a;
--: a timestamptz
--| 2024-03-10 04:00:00+00
select (select tz from t2 s order by tz desc limit 1) as a;
--: a timestamptz
--| 2024-03-10 11:00:00+00
select tz from t2 s order by tz limit 1;
--: tz timestamptz
--| 2024-03-10 04:00:00+00
select tz from t2 s order by 1 limit 1;
--: tz timestamptz
--| 2024-03-10 04:00:00+00
select * from (select tz from t2 s order by 1 limit 1) q;
--: tz timestamptz
--| 2024-03-10 04:00:00+00
select (select ts from t1 s order by 1 desc limit 1) as a;
--: a timestamp
--| 2024-03-10 23:00:00
select (select d from t1 s order by 1 desc limit 1) as a;
--: a date
--| 2024-03-17
select (select n from t1 s order by 1 desc limit 1) as a;
--: a numeric(524294)
--| 11.25
select (select iv from t1 s order by 1 desc limit 1) as a;
--: a interval
--| 2 days 08:00:00
select (select tz from t1 s order by 1 limit 1) as a;
--: a timestamptz
--| 2024-03-10 07:00:00+00
select (select tz + interval '0' from t2 s order by 1 limit 1) as a;
--: a timestamptz
--| 2024-03-10 04:00:00+00
select (select id from t1 s order by 1 desc limit 1) as a;
--: a int4
--| 9
select (select b from t1 s order by 1 desc nulls last limit 1) as a;
--: a text
--| d
select array(select tz from t2 order by 1);
--: array _timestamptz
--| {"2024-03-10 04:00:00+00","2024-03-10 05:00:00+00","2024-03-10 06:00:00+00","2024-03-10 07:00:00+00","2024-03-10 08:00:00+00","2024-03-10 09:00:00+00","2024-03-10 10:00:00+00","2024-03-10 11:00:00+00"}
select (select '2024-03-10 04:00:00+00'::timestamptz)::text;
--: timestamptz text
--| 2024-03-10 04:00:00+00
select (select max(tz) from t1);
--: max timestamptz
--| 2024-03-11 04:00:00+00
select (select max(tz) from t1) = max(tz) from t1;
--: ?column? bool
--| t
select id from t2 where tz = (select min(tz) from t2);
--: id int4
--| 0
select id from t2 where tz = (select tz from t2 order by 1 limit 1);
--: id int4
--| 0
select id from t2 where tz in (select tz from t2 order by 1 limit 2) order by 1;
--: id int4
--| 0
--| 1
select id from t2 where tz = any (select tz from t2 order by 1 limit 2) order by 1;
--: id int4
--| 0
--| 1
select id from t2 where tz > all (select tz from t2 order by 1 limit 2) order by 1;
--: id int4
--| 2
--| 3
--| 4
--| 5
--| 7
--| ~
select id from t2 where tz = any (array(select tz from t2 order by 1 limit 2)) order by 1;
--: id int4
--| 0
--| 1
select id from t2 where (id, tz) in (select id, tz from t2 order by 2 limit 2) order by 1;
--: id int4
--| 0
--| 1
select id from t2 where (id, tz) = (select id, tz from t2 order by 2 limit 1) order by 1;
--: id int4
--| 0
with c as materialized (select id, tz from t2) select * from c order by 1;
--: id int4, tz timestamptz
--| 0 | 2024-03-10 04:00:00+00
--| 1 | 2024-03-10 05:00:00+00
--| 2 | 2024-03-10 06:00:00+00
--| 3 | 2024-03-10 07:00:00+00
--| 4 | 2024-03-10 08:00:00+00
--| 5 | 2024-03-10 09:00:00+00
--| 7 | 2024-03-10 11:00:00+00
--| ~ | 2024-03-10 10:00:00+00
select coalesce((select tz from t2 order by 1 limit 1), now());
--: coalesce timestamptz
--| 2024-03-10 04:00:00+00
select (select tz from t2 order by 1 limit 1) + interval '1 hour';
--: ?column? timestamptz
--| 2024-03-10 05:00:00+00
select case when true then (select tz from t2 order by 1 limit 1) end;
--: case timestamptz
--| 2024-03-10 04:00:00+00
select extract(epoch from (select tz from t2 order by 1 limit 1));
--: extract numeric
--| 1710043200.000000
select date_trunc('day', (select tz from t2 order by 1 limit 1));
--: date_trunc timestamptz
--| 2024-03-10 00:00:00+00
select id from t2 where tz in ('2024-03-10 04:00:00+00', '2024-03-10 01:00:00') order by 1;
--: id int4
--| 0
select id, (select tz from t2 x where x.id = t2.id) from t2 order by 1;
--: id int4, tz timestamptz
--| 0 | 2024-03-10 04:00:00+00
--| 1 | 2024-03-10 05:00:00+00
--| 2 | 2024-03-10 06:00:00+00
--| 3 | 2024-03-10 07:00:00+00
--| 4 | 2024-03-10 08:00:00+00
--| 5 | 2024-03-10 09:00:00+00
--| 7 | 2024-03-10 11:00:00+00
--| ~ | ~
select id from t2 where tz not in (select ts from t2 where ts is not null) order by 1;
--! 42703 column "ts" does not exist
select id from t2 where tz in (select ts from t2 where ts is not null) order by 1;
--! 42703 column "ts" does not exist
select id from t2 where tz in (select ts from t2 x where x.id = t2.id) order by 1;
--! 42703 column "ts" does not exist
select '2024-03-10 01:00:00'::timestamptz in (select '2024-03-10 01:00:00'::timestamp);
--: ?column? bool
--| t
select '2024-03-10 01:00:00'::timestamptz = '2024-03-10 01:00:00'::timestamp;
--: ?column? bool
--| t
select id from t2 where tz = ts order by 1;
--! 42703 column "ts" does not exist
select a.id, b.id from t2 a join t2 b on a.tz = b.ts order by 1, 2;
--! 42703 column b.ts does not exist
select a.id, b.id from t2 a join t2 b on a.tz > b.d order by 1, 2;
--: id int4, id int4
--| 0 | 0
--| 0 | 1
--| 0 | 3
--| 0 | 4
--| 0 | 7
--| 0 | ~
--| 1 | 0
--| 1 | 1
--| 1 | 3
--| 1 | 4
--| 1 | 7
--| 1 | ~
--| 2 | 0
--| 2 | 1
--| 2 | 3
--| 2 | 4
--| 2 | 7
--| 2 | ~
--| 3 | 0
--| 3 | 1
--| 3 | 3
--| 3 | 4
--| 3 | 7
--| 3 | ~
--| 4 | 0
--| 4 | 1
--| 4 | 3
--| 4 | 4
--| 4 | 7
--| 4 | ~
--| 5 | 0
--| 5 | 1
--| 5 | 3
--| 5 | 4
--| 5 | 7
--| 5 | ~
--| 7 | 0
--| 7 | 1
--| 7 | 3
--| 7 | 4
--| 7 | 7
--| 7 | ~
--| ~ | 0
--| ~ | 1
--| ~ | 3
--| ~ | 4
--| ~ | 7
--| ~ | ~
select '2024-03-10 00:00:00'::timestamptz + interval '1 day';
--: ?column? timestamptz
--| 2024-03-11 00:00:00+00
select '2024-03-10 00:00:00'::timestamptz + interval '1 day' = '2024-03-11 00:00:00'::timestamptz;
--: ?column? bool
--| t
select id, tz + interval '1 day', tz - interval '1 mon', tz + '24:00'::interval from t2 order by 1;
--: id int4, ?column? timestamptz, ?column? timestamptz, ?column? timestamptz
--| 0 | 2024-03-11 04:00:00+00 | 2024-02-10 04:00:00+00 | 2024-03-11 04:00:00+00
--| 1 | 2024-03-11 05:00:00+00 | 2024-02-10 05:00:00+00 | 2024-03-11 05:00:00+00
--| 2 | 2024-03-11 06:00:00+00 | 2024-02-10 06:00:00+00 | 2024-03-11 06:00:00+00
--| 3 | 2024-03-11 07:00:00+00 | 2024-02-10 07:00:00+00 | 2024-03-11 07:00:00+00
--| 4 | 2024-03-11 08:00:00+00 | 2024-02-10 08:00:00+00 | 2024-03-11 08:00:00+00
--| 5 | 2024-03-11 09:00:00+00 | 2024-02-10 09:00:00+00 | 2024-03-11 09:00:00+00
--| 7 | 2024-03-11 11:00:00+00 | 2024-02-10 11:00:00+00 | 2024-03-11 11:00:00+00
--| ~ | 2024-03-11 10:00:00+00 | 2024-02-10 10:00:00+00 | 2024-03-11 10:00:00+00
select id, tz + '1 day' from t2 order by 1;
--: id int4, ?column? timestamptz
--| 0 | 2024-03-11 04:00:00+00
--| 1 | 2024-03-11 05:00:00+00
--| 2 | 2024-03-11 06:00:00+00
--| 3 | 2024-03-11 07:00:00+00
--| 4 | 2024-03-11 08:00:00+00
--| 5 | 2024-03-11 09:00:00+00
--| 7 | 2024-03-11 11:00:00+00
--| ~ | 2024-03-11 10:00:00+00
select id, tz + iv from t1 order by 1;
--: id int4, ?column? timestamptz
--| 2 | 2024-03-12 09:00:00+00
--| 3 | 2024-03-10 13:00:00+00
--| 5 | 2024-03-12 21:00:00+00
--| 6 | 2024-03-11 01:00:00+00
--| 8 | 2024-03-13 09:00:00+00
--| 9 | 2024-03-11 13:00:00+00
select id, sum(iv) + max(tz) from t1 group by id order by 1;
--: id int4, ?column? timestamptz
--| 2 | 2024-03-12 09:00:00+00
--| 3 | 2024-03-10 13:00:00+00
--| 5 | 2024-03-12 21:00:00+00
--| 6 | 2024-03-11 01:00:00+00
--| 8 | 2024-03-13 09:00:00+00
--| 9 | 2024-03-11 13:00:00+00
select id from t2 where tz + interval '1 day' = '2024-03-11 00:00:00' order by 1;
--: id int4
select id from t2 where tz + interval '1 day' > timestamptz '2024-03-11 00:00:00' order by 1;
--: id int4
--| 0
--| 1
--| 2
--| 3
--| 4
--| 5
--| 7
--| ~
select d + interval '1 day' > tz from t1 order by 1;
--: ?column? bool
--| t
--| t
--| t
--| t
--| t
--| t
select id, d < d + interval '0', d = d + interval '0', d >= d + interval '1 h' from t1 order by id;
--: id int4, ?column? bool, ?column? bool, ?column? bool
--| 2 | f | t | f
--| 3 | f | t | f
--| 5 | f | t | f
--| 6 | f | t | f
--| 8 | f | t | f
--| 9 | f | t | f
select id from t1 where d < d + interval '0' order by id;
--: id int4
select id from t1 where d < ts order by id;
--: id int4
--| 2
select id from t1 where d < tz order by id;
--: id int4
--| 2
select id, d < ts, d < tz, ts < tz from t1 order by id;
--: id int4, ?column? bool, ?column? bool, ?column? bool
--| 2 | t | t | t
--| 3 | f | f | t
--| 5 | f | f | t
--| 6 | f | f | t
--| 8 | f | f | t
--| 9 | f | f | t
select date '2024-03-10' < (date '2024-03-10' + interval '0');
--: ?column? bool
--| f
select date '2024-03-10' = (date '2024-03-10' + interval '0');
--: ?column? bool
--| t
select date '2024-03-10' < timestamptz '2024-03-10 00:00';
--: ?column? bool
--| f
select id from t2 where d in (select ts from t2) order by 1;
--! 42703 column "ts" does not exist
select id from t2 where d in (select tz from t2) order by 1;
--: id int4
select interval '5 us' / 2, interval '1 us' / 2, interval '3 us' / 2, interval '1 mon' / 7, interval '1 day' / 7, interval '1 us' * 0.5, interval '1 us' * 1.5, interval '1 mon 1 day 1 us' * 0.3;
--: ?column? interval, ?column? interval, ?column? interval, ?column? interval, ?column? interval, ?column? interval, ?column? interval, ?column? interval
--| 00:00:00.000002 | 00:00:00 | 00:00:00.000002 | 4 days 06:51:25.6896 | 03:25:42.857143 | 00:00:00 | 00:00:00.000002 | 9 days 07:12:00
select distinct null::int as x, a from t2 order by x, a;
--: x int4, a int4
--| ~ | 0
--| ~ | 1
--| ~ | 2
--| ~ | ~
select distinct 1 as x, a from t2 order by 1, 2;
--: x int4, a int4
--| 1 | 0
--| 1 | 1
--| 1 | 2
--| 1 | ~
select distinct 1 as x, a from t2 order by 2;
--: x int4, a int4
--| 1 | 0
--| 1 | 1
--| 1 | 2
--| 1 | ~
select distinct 1 as x, a from t2 order by a;
--: x int4, a int4
--| 1 | 0
--| 1 | 1
--| 1 | 2
--| 1 | ~
select distinct a, 1 as x from t2 order by 1;
--: a int4, x int4
--| 0 | 1
--| 1 | 1
--| 2 | 1
--| ~ | 1
select distinct a + 1 as x, 1 as y from t2 order by 1;
--: x int4, y int4
--| 1 | 1
--| 2 | 1
--| 3 | 1
--| ~ | 1
select distinct a + 1 as x, 1 as y from t2 order by 2, 1;
--: x int4, y int4
--| 1 | 1
--| 2 | 1
--| 3 | 1
--| ~ | 1
select distinct 'x'::text as x, a from t2 order by 1, 2 desc;
--: x text, a int4
--| x | ~
--| x | 2
--| x | 1
--| x | 0
select distinct a, b from t2 order by 1, 2;
--: a int4, b text
--| 0 | d
--| 1 | c
--| 1 | ~
--| 2 | b
--| ~ | b
--| ~ | d
select distinct (select 1) as x, a from t2 order by 1, 2;
--: x int4, a int4
--| 1 | 0
--| 1 | 1
--| 1 | 2
--| 1 | ~
select 1 as x, a from t2 order by 1, 2;
--: x int4, a int4
--| 1 | 0
--| 1 | 1
--| 1 | 1
--| 1 | 1
--| 1 | 1
--| 1 | 2
--| 1 | ~
--| 1 | ~
select max(id) over (partition by b) as x from t2 order by 1;
--: x int4
--| 2
--| 2
--| 4
--| 4
--| 5
--| 5
--| 7
--| 7
select max(id) over (partition by b) + 1 as x from t2 order by 1;
--: x int4
--| 3
--| 3
--| 5
--| 5
--| 6
--| 6
--| 8
--| 8
select -max(id) over (partition by b) as x, id from t2 order by 1, 2;
--: x int4, id int4
--| -7 | 3
--| -7 | 7
--| -5 | 1
--| -5 | 5
--| -4 | 0
--| -4 | 4
--| -2 | 2
--| -2 | ~
select coalesce(max(id) over (partition by b), 0) as x, id from t2 order by x desc, 2;
--: x int4, id int4
--| 7 | 3
--| 7 | 7
--| 5 | 1
--| 5 | 5
--| 4 | 0
--| 4 | 4
--| 2 | 2
--| 2 | ~
select id, max(id) over (partition by b) from t2 order by max(id) over (partition by b), id;
--: id int4, max int4
--| 2 | 2
--| ~ | 2
--| 0 | 4
--| 4 | 4
--| 1 | 5
--| 5 | 5
--| 3 | 7
--| 7 | 7
select id, max(id) over (partition by b) + 1 from t2 order by max(id) over (partition by b) + 1, id;
--: id int4, ?column? int4
--| 2 | 3
--| ~ | 3
--| 0 | 5
--| 4 | 5
--| 1 | 6
--| 5 | 6
--| 3 | 8
--| 7 | 8
select (rank() over (order by id))::text as x from t2 order by 1 desc;
--: x text
--| 8
--| 7
--| 6
--| 5
--| 4
--| 3
--| 2
--| 1
select id + rank() over (order by id) as x, b from t2 order by 2, 1;
--: x int8, b text
--| 3 | b
--| 11 | b
--| 5 | c
--| ~ | c
--| 7 | d
--| 14 | d
--| 1 | ~
--| 9 | ~
select case when f then 1 else rank() over (order by id) end as x, b from t2 order by 1, 2;
--: x int8, b text
--| 1 | c
--| 1 | c
--| 1 | ~
--| 1 | ~
--| 2 | b
--| 4 | d
--| 6 | b
--| 7 | d
select (g.i)::small as b from generate_series(1, 3) g (i);
--: b int4
--| 1
--| 2
--| 3
select g.i as b, sum(1) over (order by i) from generate_series(1, 3) g (i);
--: b int4, sum int8
--| 1 | 1
--| 2 | 2
--| 3 | 3
select g.i as b, sum(1) over (order by g.i) from generate_series(1, 3) g (i);
--: b int4, sum int8
--| 1 | 1
--| 2 | 2
--| 3 | 3
select g.i as b, sum(1) over (partition by g.i order by g.i) from generate_series(1, 3) g (i) where true;
--: b int4, sum int8
--| 1 | 1
--| 2 | 1
--| 3 | 1
select min(t1.i) over (partition by 1) as k from generate_series(1, 2) t1 (i);
--: k int4
--| 1
--| 1
select sum(3.75) over (partition by g.i) as a from generate_series(1, 3) g (i);
--: a numeric
--| 3.75
--| 3.75
--| 3.75
select min(t1.i) over () as k from generate_series(1, 2) t1;
--! 42703 column t1.i does not exist
select min(w.i) over () as y from generate_series(1, 0) w (i) where w.i < 7;
--: y int4
select 'ok'::mood as d from generate_series(1, 2) x (i) where x.i is distinct from (case when false then x.i else 1 end);
--: d mood
--| ok
select 'ok'::mood as d from generate_series(1, 2) x (i) where x.i > 1;
--: d mood
--| ok
select 1 as d from generate_series(1, 2) x (i) where coalesce(x.i, 1) > 1;
--: d int4
--| 1
select s.i as c, 'z'::text as d from generate_series(1, 3) s (i) where (null::numeric > 0) order by 1, 2;
--: c int4, d text
select s.i as c, 'z'::text as d from generate_series(1, 3) s (i) order by 1, 2;
--: c int4, d text
--| 1 | z
--| 2 | z
--| 3 | z
select i as y from generate_series(1, 2) g (i) order by g.i + 0;
--: y int4
--| 1
--| 2
select g.i as y, (null::interval / 2) as d from generate_series(1, 2) g (i) order by g.i + 0, 1 nulls first, 2;
--: y int4, d interval
--| 1 | ~
--| 2 | ~
select max(1) over (partition by q.i) as y, (case q.i when 1 then 2 else q.i end) as c from generate_series(1, 3) q (i);
--: y int4, c int4
--| 1 | 2
--| 1 | 2
--| 1 | 3
select g.i from generate_series(1, 2) g (i), v_agg t1;
--: i int4
--| 1
--| 1
--| 1
--| 1
--| 2
--| 2
--| 2
--| 2
select t1.b from v_agg t1 cross join v_dist v_dist;
--: b text
--| d
--| d
--| d
--| d
--| d
--| d
--| a
--| a
--| a
--| a
--| a
--| a
--| c
--| c
--| c
--| c
--| c
--| c
--| d
--| d
--| d
--| d
--| d
--| d
select * from v_nest;
--: id int4, a int4, b text
--| 2 | 3 | c
--| 5 | 2 | a
select v.* from v_nest v join t3 on t3.id = v.id;
--: id int4, a int4, b text
--| 2 | 3 | c
select t1.b as a from v_agg t1 cross join v_dist v_dist where true order by 1;
--: a text
--| a
--| a
--| a
--| a
--| a
--| a
--| c
--| c
--| c
--| c
--| c
--| c
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
select 1 from (select t1.b from v_agg t1 cross join v_dist v_dist) y except select id from v_nest;
--: ?column? int4
--| 1
select 1 except select id from v_nest w full join t3 t1 using (id);
--: ?column? int4
--| 1
select max(t1.b) over () as d from v_agg t1 cross join v_dist v_dist;
--: d text
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
--| d
(select max(3) as y from (select true as c from v_agg) y (x) where y.x) except (select 1);
--: y int4
--| 3
(select max(3) as y from (select 1 as x from v_agg) y) except (select 1);
--: y int4
--| 3
select max(3) as y from (select true as c from v_agg) y (x) where y.x;
--: y int4
--| 3
select i from generate_series(1,3) s (i) order by 1,2;
--! 42P10 ORDER BY position 2 is not in select list
select i, i+1 from generate_series(1,3) s (i) order by 1,2;
--: i int4, ?column? int4
--| 1 | 2
--| 2 | 3
--| 3 | 4
select x.id from t1 x left join (select id as a from t2) y on (y.a < x.a) order by 1;
--: id int4
--| 2
--| 2
--| 3
--| 5
--| 6
--| 6
--| 8
--| 9
select x.id from t1 x left join (select id from t2) y (a) on (y.a < x.a) order by 1;
--: id int4
--| 2
--| 2
--| 3
--| 5
--| 6
--| 6
--| 8
--| 9
select * from t1 a left join t2 b using (id) where id = 1;
--: id int4, a int4, b text, n numeric(524294), f bool, d date, ts timestamp, tz timestamptz, ch bpchar(9), m mood, dm int4, arr _int4, j jsonb, iv interval, k int8, r float8, a int4, b text, d date, tz timestamptz, n numeric, ch bpchar(9), k int8, f bool
select a.id, id from t1 a full join t2 b using (id) where id = 1 order by id;
--! 42702 ORDER BY "id" is ambiguous
select coalesce(id,0), coalesce(w.id,0), count(*) from t1 w group by coalesce(id,0), coalesce(w.id,0) order by 1;
--: coalesce int4, coalesce int4, count int8
--| 2 | 2 | 1
--| 3 | 3 | 1
--| 5 | 5 | 1
--| 6 | 6 | 1
--| 8 | 8 | 1
--| 9 | 9 | 1
select (select count(*) from r) from (select 1) q;
--! 42P01 relation "r" does not exist
with recursive r as (select 1 i union all select i+1 from r where i < 3) select (select count(*) from r), (select max(i) from r) from t1;
--: count int8, max int4
--| 3 | 3
--| 3 | 3
--| 3 | 3
--| 3 | 3
--| 3 | 3
--| 3 | 3
with recursive r as (select 1 i union all select i+1 from r where i < 3) select id from t1 where exists (select 1 from r where r.i = t1.id) order by 1;
--: id int4
--| 2
--| 3
with recursive r as (select 1 i union all select i+1 from r where i < 3) select id from t1 where id in (select i from r) order by 1;
--: id int4
--| 2
--| 3
select * from (select 1 as x) s, lateral (select s.x + 1 as y) q, lateral (select q.y + s.x as z) w;
--: x int4, y int4, z int4
--| 1 | 2 | 3
select * from lateral (select 1 as y) q;
--: y int4
--| 1
select * from lateral (select 1 as y) q left join lateral (select q.y + 1 as z) r on true;
--: y int4, z int4
--| 1 | 2
select g, count(*) from generate_series(1, 3) g group by g order by g;
--: g int4, count int8
--| 1 | 1
--| 2 | 1
--| 3 | 1
select g, count(*) from generate_series(1::int8, 3) g group by g order by g;
--: g int8, count int8
--| 1 | 1
--| 2 | 1
--| 3 | 1
select g from generate_series(1::int8, 3) g;
--: g int8
--| 1
--| 2
--| 3
select nosuch from generate_series(1, 3) g;
--! 42703 column "nosuch" does not exist
select g.nosuch from generate_series(1, 3) g;
--! 42703 column g.nosuch does not exist
select g from generate_series(1, 2) g (i);
--: g int4
--| 1
--| 2
select g.* from generate_series(1, 2) g (i);
--: i int4
--| 1
--| 2
select i::mood2 from generate_series(1, 2) g (i);
--! 42704 type "mood2" does not exist
select max(g) m, 'ok'::mood from generate_series(1, 3) g;
--: m int4, mood mood
--| 3 | ok
select row_number() over (), g.* from generate_series(1, 2) g (i);
--: row_number int8, i int4
--| 1 | 1
--| 2 | 2
select g, row_number() over () from generate_series(1, 2) g (i);
--: g int4, row_number int8
--| 1 | 1
--| 2 | 2
select i from generate_series(1, 3) g (i) order by nosuch;
--! 42703 column "nosuch" does not exist
select i as x from generate_series(1, 3) g (i) order by x desc;
--: x int4
--| 3
--| 2
--| 1
select i as x from generate_series(1, 3) g (i) order by g desc;
--: x int4
--| 3
--| 2
--| 1
select g.i as x from generate_series(1, 3) g (i) order by g.i desc;
--: x int4
--| 3
--| 2
--| 1
select g from generate_series(1, 3) as g (i) order by 1 desc;
--: g int4
--| 3
--| 2
--| 1
select * from generate_series(1, 3) order by generate_series desc;
--: generate_series int4
--| 3
--| 2
--| 1
select generate_series.generate_series from generate_series(1, 3);
--: generate_series int4
--| 1
--| 2
--| 3
select generate_series from generate_series(1, 3) order by 1;
--: generate_series int4
--| 1
--| 2
--| 3
select (select m as id from t2 w order by 1 limit 1) as b from t3 x order by 1;
--: b mood
--| sad
--| sad
--| sad
--| happy
--| happy
--| happy
select (select x.m) as b from t3 x order by 1;
--: b mood
--| sad
--| sad
--| sad
--| happy
--| happy
--| happy
select (select x.m from t2 w limit 1) as b, x.id from t3 x order by 1, 2;
--: b mood, id int4
--| sad | 0
--| sad | 4
--| sad | 8
--| happy | 2
--| happy | 6
--| happy | 10
select (select max(x.m) from t2 w) as b from t3 x order by 1;
--! 21000 more than one row returned by a subquery used as an expression
select x.id from t3 x order by (select x.m), 1;
--: id int4
--| 0
--| 4
--| 8
--| 2
--| 6
--| 10
select distinct (select x.m) as b from t3 x order by 1 desc;
--: b mood
--| happy
--| sad
select max((select x.m)) from t3 x;
--: max mood
--| happy
select x.id from t3 x where (select x.m) > 'ok' order by 1;
--: id int4
--| 2
--| 6
--| 10
select row_number() over (order by (select x.m), id), x.id from t3 x order by 1;
--: row_number int8, id int4
--| 1 | 0
--| 2 | 4
--| 3 | 8
--| 4 | 2
--| 5 | 6
--| 6 | 10
select (min(b))::char(5) from t1;
--: min bpchar(9)
--| a    
select null::char(5) as a, 'x2   '::char(5) as k from t1 limit 1;
--: a bpchar(9), k bpchar(9)
--| ~ | x2   
select distinct null::char(5) as a, 'x2   '::char(5) as k from t1;
--: a bpchar(9), k bpchar(9)
--| ~ | x2   
select coalesce(ch, ch) as d from t1 order by id;
--: d bpchar(9)
--| x2   
--| x0   
--| x2   
--| x0   
--| x2   
--| x0   
select coalesce(0, 0) as k from t1 except all select n from t1;
--: k numeric
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
select coalesce(0, 0) as k from t1 except all select sum(n) over () from t1;
--: k numeric
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
select case when id = 1 then 0 else 1 end as k from t1 union select n from t1 order by 1;
--: k numeric
--| 1
--| 2.50
--| 3.75
--| 6.25
--| 7.50
--| 10.00
--| 11.25
select extract(hour from (select min('2024-03-10 07:00:00+00'::timestamptz) from (select bool_or(t1.f) as d from t2 s having true) t1))::int as x from t1;
--: x int4
--| 7
select (select min(1) from (select bool_or(t1.f) as d) q) as x from t1;
--: x int4
--| 1
select (select d from (select bool_or(t1.f) as d) q) as x from t1;
--: x bool
--| f
select (select d from (select bool_or(t1.f) as d from t2) q) as x, count(*) from t1;
--! 21000 more than one row returned by a subquery used as an expression
select coalesce(s.y, 0) as c, (array_agg(y order by y))[1] as z from (select a as y from t2) s group by coalesce(s.y, 0) order by 1;
--: c int4, z int4
--| 0 | 0
--| 1 | 1
--| 2 | 2
select count(*) from v_sub t2 where t2 is null;
--: count int8
--| 0
select count(*) from v_sub t2 left join t1 on t1.id = t2.id + 5 where t1 is null;
--: count int8
--| 5
select (t2)::text from v_sub t2 left join t3 on t2.a = t3.a order by 1;
--: t2 text
--| (2,b,2)
--| (3,,)
--| (5,c,1)
--| (5,c,1)
--| (5,c,1)
--| (6,b,2)
--| (8,d,0)
--| (8,d,0)
--| (8,d,0)
--| (9,c,1)
--| (9,c,1)
--| (9,c,1)
select coalesce((case when false then nullif(id, 'a') else 1 end), 2) from t1;
--! 22P02 invalid input syntax for type integer: "a"
select case when false then nullif(id, 'a') else 1 end from t1;
--! 22P02 invalid input syntax for type integer: "a"
select (select x from (select (select t.a from t2 t where t.id = s.id) x from t1 s) q limit 1);
--: x int4
--| 1
select (select max(x) from (select (select t.a from t2 t where t.id = s.id) x from t1 s) q);
--: max int4
--| 2
select (select x from (select (select t.a from t2 t where t.id = s.id) x from t1 s) q order by x limit 1);
--: x int4
--| 0
select (select x from (select (select t.a from t2 t where t.id = s.id) x from t1 s) q order by x limit 1) from t3;
--: x int4
--| 0
--| 0
--| 0
--| 0
--| 0
--| 0
select a from t3 where a in (select x from (select (select t.a from t2 t where t.id = s.id) x from t1 s) q) order by 1;
--: a int4
--| 0
--| 0
--| 0
--| 1
--| 1
--| 1
select (select b from v_sub order by b limit 1);
--: b text
--| b
select (select b from v_sub limit 1);
--: b text
--| b
select exists (select b from v_sub where b > 'a');
--: exists bool
--| t
select sum(a) over (partition by (select x.b)), x.id from t3 x order by 2;
--: sum int8, id int4
--| 0 | 0
--| 3 | 2
--| 0 | 4
--| 3 | 6
--| 0 | 8
--| 3 | 10
(select max(3) as y from (select true as c from v_agg t1 cross join v_dist v_dist) y (x) where y.x) except (select 1);
--: y int4
--| 3
select max(3) as y from (select true as c from v_agg t1 cross join v_dist v_dist) y (x) where y.x;
--: y int4
--| 3
select max(3) as y from (select true as c from v_agg t1, t2) y (x) where y.x;
--: y int4
--| 3
select max(3) as y from (select true as c from v_agg t1) y (x) where y.x;
--: y int4
--| 3
select max(3) as y from (select max(t1.b) over () as d, true as c from v_agg t1 cross join v_dist v_dist) y (x) where y.c;
--: y int4
--| 3
select y.c from (select max(t1.b) over () as d, true as c from v_agg t1 cross join v_dist v_dist) y (x) where y.c;
--: c bool
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
--| t
select y.c from (select max(t1.b) over () as d, true as c from v_agg t1) y (x) where y.c;
--: c bool
--| t
--| t
--| t
--| t
select max(3) from (select max(t1.b) over () as d, true as c from v_agg t1) y (x) where y.c;
--: max int4
--| 3
select max(3) from (select max(t1.b) as d, true as c from v_agg t1) y (x) where y.c;
--: max int4
--| 3
select max(3) from (select distinct true as c from v_agg t1) y (x) where y.x;
--: max int4
--| 3
select count(*) from (select distinct true as c from v_agg t1 limit 3) y (x) where y.x;
--: count int8
--| 1
select count(*) from (select a from v_agg t1 union select a from v_dist) y where y.a = 1;
--: count int8
--| 1
select count(*) from (select t1.b from v_agg t1 cross join v_dist v_dist) y;
--: count int8
--| 24
select distinct on (b) -1 as b from v_nest w full join t3 t1 using (b) order by 1;
--: b int4
--| -1
select b from v_nest w full join t3 t1 using (b) order by 1;
--: b text
--| a
--| c
--| c1
--| c1
--| c1
--| ~
--| ~
--| ~
select distinct on (b) b from v_nest w full join t3 t1 using (b) order by 1;
--: b text
--| a
--| c
--| c1
--| ~
select id, tz, count(*) over (order by tz range between '1 day'::interval preceding and current row) from t2 order by 1;
--: id int4, tz timestamptz, count int8
--| 0 | 2024-03-10 04:00:00+00 | 1
--| 1 | 2024-03-10 05:00:00+00 | 2
--| 2 | 2024-03-10 06:00:00+00 | 3
--| 3 | 2024-03-10 07:00:00+00 | 4
--| 4 | 2024-03-10 08:00:00+00 | 5
--| 5 | 2024-03-10 09:00:00+00 | 6
--| 7 | 2024-03-10 11:00:00+00 | 8
--| ~ | 2024-03-10 10:00:00+00 | 7
select id, tz, count(*) over (order by tz range between '1 day'::interval preceding and '23 hours 30 min'::interval following) from t1 order by 1;
--: id int4, tz timestamptz, count int8
--| 2 | 2024-03-10 07:00:00+00 | 6
--| 3 | 2024-03-10 10:00:00+00 | 6
--| 5 | 2024-03-10 16:00:00+00 | 6
--| 6 | 2024-03-10 19:00:00+00 | 6
--| 8 | 2024-03-11 01:00:00+00 | 6
--| 9 | 2024-03-11 04:00:00+00 | 6
select i, t, count(*) over (order by t range between '1 day'::interval preceding and current row) from (values (1,'2024-03-09 12:00'::timestamptz),(2,'2024-03-10 12:00'),(3,'2024-03-11 11:30'),(4,'2024-11-02 12:00'),(5,'2024-11-03 12:00'),(6,'2024-11-03 11:00')) v(i,t) order by 1;
--: i int4, t timestamptz, count int8
--| 1 | 2024-03-09 12:00:00+00 | 1
--| 2 | 2024-03-10 12:00:00+00 | 2
--| 3 | 2024-03-11 11:30:00+00 | 2
--| 4 | 2024-11-02 12:00:00+00 | 1
--| 5 | 2024-11-03 12:00:00+00 | 3
--| 6 | 2024-11-03 11:00:00+00 | 2
select i, t, count(*) over (order by t range between '1 month'::interval preceding and current row) from (values (1,'2024-02-29'::date),(2,'2024-03-29'),(3,'2024-03-31'),(4,'2024-04-30')) v(i,t) order by 1;
--: i int4, t date, count int8
--| 1 | 2024-02-29 | 1
--| 2 | 2024-03-29 | 2
--| 3 | 2024-03-31 | 3
--| 4 | 2024-04-30 | 2
select i, t, count(*) over (order by t desc range between '1 day'::interval preceding and current row) from (values (1,'2024-03-09 12:00'::timestamptz),(2,'2024-03-10 12:00'),(3,'2024-03-11 11:30'),(4,'2024-11-02 12:00'),(5,'2024-11-03 12:00'),(6,'2024-11-03 11:00')) v(i,t) order by 1;
--: i int4, t timestamptz, count int8
--| 1 | 2024-03-09 12:00:00+00 | 2
--| 2 | 2024-03-10 12:00:00+00 | 2
--| 3 | 2024-03-11 11:30:00+00 | 1
--| 4 | 2024-11-02 12:00:00+00 | 3
--| 5 | 2024-11-03 12:00:00+00 | 1
--| 6 | 2024-11-03 11:00:00+00 | 2
with recursive rc as (select 1 i union all select i+1 from rc where i < 3) select (select count(*)::int from rc y full join chi q on y.i = q.id where false) as k from rc order by 1;
--: k int4
--| 0
--| 0
--| 0
with recursive rc as (select 1 i union all select i+1 from rc where i < 3) select (select count(*)::int from rc y join chi q on y.i = q.id) as k from rc order by 1;
--: k int4
--| 1
--| 1
--| 1
with recursive rc as (select 1 i union all select i+1 from rc where i < 3) select (select count(*)::int from rc y, chi q) as k from rc order by 1;
--: k int4
--| 6
--| 6
--| 6
with recursive rc as (select 1 i union all select i+1 from rc where i < 3) select (select count(*)::int from rc y, chi q) as k from rc join rc q using (i) order by 1;
--: k int4
--| 6
--| 6
--| 6
with recursive rc as (select 1 i union all select i+1 from rc where i < 3) select 1 as k from rc join rc q using (i) where exists (select 1 from rc z where z.i = rc.i) order by 1;
--: k int4
--| 1
--| 1
--| 1
with recursive rc as (select 1 i union all select i+1 from rc where i < 3 and not exists (select 1 from t2)) select * from rc;
--: i int4
--| 1
with recursive rc as (select 1 i union all select i+1 from rc where i < 3 and exists (select 1 from t2 where t2.id = rc.i)) select * from rc;
--: i int4
--| 1
--| 2
--| 3
with recursive rc as (select 1 i union all select i+1 from rc where i < 3) select (select i from rc where i = t2.id) from t2 order by 1;
--: i int4
--| 1
--| 2
--| 3
--| ~
--| ~
--| ~
--| ~
--| ~
with recursive rc as (select 1 i union all select i+1 from rc where i < 3), b as (select (select max(i) from rc) m) select * from b;
--: m int4
--| 3
select distinct m from t1 order by 1;
--: m mood
--| sad
--| ok
--| happy
--| ~
select distinct m, a from t1 order by 1, 2;
--: m mood, a int4
--| sad | 0
--| ok | 1
--| happy | 2
--| ~ | ~
select distinct coalesce(m, 'ok') as x from t1 order by 1;
--: x mood
--| sad
--| ok
--| happy
select distinct coalesce(m, 'ok') as x from t1 order by x desc;
--: x mood
--| happy
--| ok
--| sad
select distinct coalesce(m, 'ok') from t1 order by coalesce(m, 'ok');
--: coalesce mood
--| sad
--| ok
--| happy
select distinct greatest(m, 'ok') as x, a from t1 order by 1, 2;
--: x mood, a int4
--| ok | 0
--| ok | 1
--| ok | ~
--| happy | 2
select distinct m from t1 order by a;
--! 42P10 for SELECT DISTINCT, ORDER BY expressions must appear in select list
select distinct 'ok'::mood as x from t1 order by 1;
--: x mood
--| ok
select id from t1 union select n from t1 order by 1;
--: id numeric
--| 2
--| 2.50
--| 3
--| 3.75
--| 5
--| 6
--| 6.25
--| 7.50
--| 8
--| 9
--| 10.00
--| 11.25
select 0 from t1 union select n from t1 order by 1;
--: ?column? numeric
--| 0
--| 2.50
--| 3.75
--| 6.25
--| 7.50
--| 10.00
--| 11.25
select coalesce(id, 0) from t1 union select n from t1 order by 1;
--: coalesce numeric
--| 2
--| 2.50
--| 3
--| 3.75
--| 5
--| 6
--| 6.25
--| 7.50
--| 8
--| 9
--| 10.00
--| 11.25
select coalesce(0, 0) from t1 union select n from t1 order by 1;
--: coalesce numeric
--| 0
--| 2.50
--| 3.75
--| 6.25
--| 7.50
--| 10.00
--| 11.25
select (case when true then 0 end) from t1 union select n from t1 order by 1;
--: case numeric
--| 0
--| 2.50
--| 3.75
--| 6.25
--| 7.50
--| 10.00
--| 11.25
select (case when id = 1 then 0 end) from t1 union select n from t1 order by 1;
--: case numeric
--| 2.50
--| 3.75
--| 6.25
--| 7.50
--| 10.00
--| 11.25
--| ~
select id + 1 from t1 union select n from t1 order by 1;
--: ?column? numeric
--| 2.50
--| 3
--| 3.75
--| 4
--| 6
--| 6.25
--| 7
--| 7.50
--| 9
--| 10
--| 11.25
select n from t1 union select coalesce(id, 0) from t1 order by 1;
--: n numeric
--| 2
--| 2.50
--| 3
--| 3.75
--| 5
--| 6
--| 6.25
--| 7.50
--| 8
--| 9
--| 10.00
--| 11.25
select coalesce(0, 0) union select n from t1 order by 1;
--: coalesce numeric
--| 0
--| 2.50
--| 3.75
--| 6.25
--| 7.50
--| 10.00
--| 11.25
select coalesce(k, 0) from t1 union select id from t1 order by 1;
--: coalesce int8
--| 2
--| 3
--| 5
--| 6
--| 8
--| 9
--| 20
--| 30
--| 50
--| 60
--| 80
--| 90
select coalesce(id, 0) from t1 union select k from t1 order by 1;
--: coalesce int8
--| 2
--| 3
--| 5
--| 6
--| 8
--| 9
--| 20
--| 30
--| 50
--| 60
--| 80
--| 90
select coalesce(id, 0) from t1 union select r from t1 order by 1;
--: coalesce float8
--| 1
--| 1.5
--| 2
--| 2.5
--| 3
--| 4
--| 4.5
--| 5
--| 6
--| 8
--| 9
select id from t1 where a in (select n from t1) order by 1;
--: id int4
select * from (select distinct on (u.key) * from (select id as k, count(*) filter (where f) as y from t1 t1 where f group by grouping sets ((id), (id), ())) u (key, val) order by u.key, u.val) s order by 1;
--: key int4, val int8
--| ~ | 0
select * from (select id as k, count(*) filter (where f) as y from t1 t1 where f group by grouping sets ((id), ())) u (key, val) order by 1;
--: key int4, val int8
--| ~ | 0
select * from (select id as k, count(*) as y from t1 t1 where f group by grouping sets ((id), ())) u (key, val) order by 1;
--: key int4, val int8
--| ~ | 0
select * from t2, (select u.key from (select id as k from t1 where f) u (key) where key is not null) s where t2.id = s.key and f;
--: id int4, a int4, b text, d date, tz timestamptz, n numeric, ch bpchar(9), k int8, f bool, key int4
select * from t2, (select distinct u.key from (select id as k from t1 where f) u (key)) s where t2.id = s.key and f order by 1;
--: id int4, a int4, b text, d date, tz timestamptz, n numeric, ch bpchar(9), k int8, f bool, key int4
select * from t2, (select distinct on (u.key) u.key from (select id as k from t1 where f) u (key)) s where t2.id = s.key and f order by 1;
--: id int4, a int4, b text, d date, tz timestamptz, n numeric, ch bpchar(9), k int8, f bool, key int4
select * from t2, (select distinct on (u.key) * from (select id as k from t1 where f) u (key) order by u.key) s where t2.id = s.key and f order by 1;
--: id int4, a int4, b text, d date, tz timestamptz, n numeric, ch bpchar(9), k int8, f bool, key int4
select (select distinct m as b from t2 where f order by 1 limit 1) as y from t3 w;
--: y mood
--| sad
--| happy
--| sad
--| happy
--| sad
--| happy
select (select distinct m as b from t2 where f limit 1) as y from t3 w;
--: y mood
--| sad
--| happy
--| sad
--| happy
--| sad
--| happy
select (select m as b from t2 where f limit 1) as y from t3 w;
--: y mood
--| sad
--| happy
--| sad
--| happy
--| sad
--| happy
select count(*)::int as id, min(t1.a) as k, min('ok'::mood) as b from (select 1 as c) q right join v_outer t1 on (q.c = t1.id and false);
--: id int4, k int4, b mood
--| 8 | 1 | ok
select min('ok'::mood) as b from t1;
--: b mood
--| ok
select array_agg(c order by c) as a from (select dm as c from t1 where false) q right join t2 on false;
--: a _small
--| {NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL}
select array_agg(c) as a from (select 1 as c) q right join t2 on false;
--: a _int4
--| {NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL}
select array_agg(c order by c) as a from (select 1 as c) q right join t2 on false;
--: a _int4
--| {NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL}
select array_agg(c order by c) as a from (select id as c from t1) q right join t2 on false;
--: a _int4
--| {NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL}
select id from t2 where exists (select 1 from (select id as key from t1 where f) s where t2.id = s.key and f) order by 1;
--: id int4
select id, (select count(*) from (select id as key from t1 where f) s where f) from t2 order by 1;
--: id int4, count int8
--| 0 | 0
--| 1 | 0
--| 2 | 0
--| 3 | 0
--| 4 | 0
--| 5 | 0
--| 7 | 0
--| ~ | 0
select id, (select count(*) from (select a as key from t1) s where a = key) from t2 order by 1;
--: id int4, count int8
--| 0 | 2
--| 1 | 0
--| 2 | 2
--| 3 | 1
--| 4 | 2
--| 5 | 2
--| 7 | 0
--| ~ | 2
select id, (select count(*) from (values (1)) s(key) where a = key and exists (select 1 from t1 where a = 2)) from t2 order by 1;
--: id int4, count int8
--| 0 | 1
--| 1 | 0
--| 2 | 1
--| 3 | 0
--| 4 | 1
--| 5 | 0
--| 7 | 0
--| ~ | 1
select id, (select count(*) from (values (1)) s(key) where a = key and exists (select 1 from t1 where a = key)) from t2 order by 1;
--: id int4, count int8
--| 0 | 1
--| 1 | 0
--| 2 | 1
--| 3 | 0
--| 4 | 1
--| 5 | 0
--| 7 | 0
--| ~ | 1
select id, (select count(*) from (select a as key from t1) s join t3 on a = key) from t2 order by 1;
--: id int4, count int8
--| 0 | 9
--| 1 | 9
--| 2 | 9
--| 3 | 9
--| 4 | 9
--| 5 | 9
--| 7 | 9
--| ~ | 9
select id, (select count(*) from (select a as key from t1) s, (select 1 as one from t3 where a = 1) r where a = key) from t2 order by 1;
--: id int4, count int8
--| 0 | 6
--| 1 | 0
--| 2 | 6
--| 3 | 3
--| 4 | 6
--| 5 | 6
--| 7 | 0
--| ~ | 6
select id, (select string_agg(key::text, $$,$$ order by key) from (with w as (select a as key from t1) select * from w) s where a = key) from t2 order by 1;
--: id int4, string_agg text
--| 0 | 1,1
--| 1 | ~
--| 2 | 1,1
--| 3 | 0
--| 4 | 1,1
--| 5 | 2,2
--| 7 | ~
--| ~ | 1,1
select id, (select count(*) from (select a as key from t1 order by a) s where a is null) from t2 order by 1;
--: id int4, count int8
--| 0 | 0
--| 1 | 6
--| 2 | 0
--| 3 | 0
--| 4 | 0
--| 5 | 0
--| 7 | 6
--| ~ | 0
select id, (select count(distinct x) from (select r as c, a as x from t4 q) q) from t3 order by 1;
--: id int4, count int8
--| 0 | 3
--| 2 | 3
--| 4 | 3
--| 6 | 3
--| 8 | 3
--| 10 | 3
select id, (select count(distinct x) from (select distinct r as c, a as x from t4 q where false) q) from t3 order by 1;
--: id int4, count int8
--| 0 | 0
--| 2 | 0
--| 4 | 0
--| 6 | 0
--| 8 | 0
--| 10 | 0
select id, (select count(distinct x) from (select r as c, a as x from t4 q) q right join t4 on false) from t3 order by 1;
--: id int4, count int8
--| 0 | 0
--| 2 | 0
--| 4 | 0
--| 6 | 0
--| 8 | 0
--| 10 | 0
select t3.id, t1.d from t3, lateral (select count(*) as d from ((select b as c, r as d from t4) union (select b, r from t4)) w) t1 order by 1;
--: id int4, d int8
--| 0 | 4
--| 2 | 4
--| 4 | 4
--| 6 | 4
--| 8 | 4
--| 10 | 4
select t3.id, t1.d from t3, lateral (select count(*) as d from ((select b as c, r as d from t4) union (select v_union.b, t3.r from v_union)) w) t1 order by 1;
--: id int4, d int8
--| 0 | 6
--| 2 | 6
--| 4 | 6
--| 6 | 6
--| 8 | 6
--| 10 | 6
select t3.id, t1.d from t3, lateral (select count(*) as d from ((select b as c, r as d, ts as x from t4) union (select v_union.b, t3.r, ts from v_union)) w) t1 order by 1;
--: id int4, d int8
--| 0 | 13
--| 2 | 13
--| 4 | 13
--| 6 | 13
--| 8 | 13
--| 10 | 13
select a, exists (select 3.75 as y from v_plain where f) from v_const q order by 1, 2;
--: a int4, exists bool
--| 7 | f
--| 7 | f
--| 7 | f
--| 7 | f
--| 7 | t
--| 7 | t
--| 7 | t
--| 7 | t
select a, exists (select 3.75 as y from v_plain where f group by b) from v_const q order by 1, 2;
--: a int4, exists bool
--| 7 | f
--| 7 | f
--| 7 | f
--| 7 | f
--| 7 | t
--| 7 | t
--| 7 | t
--| 7 | t
select a, exists (select 3.75 as y from v_plain where f group by coalesce(b, 'n')) from v_const q order by 1, 2;
--: a int4, exists bool
--| 7 | f
--| 7 | f
--| 7 | f
--| 7 | f
--| 7 | t
--| 7 | t
--| 7 | t
--| 7 | t
select distinct f as a from v_const q where exists (select 3.75 as y from v_plain where f group by coalesce(b, 'n')) order by 1;
--: a bool
--| t
select id, (select count(*) from (select f as x from v_union) u where u.x) from t1 order by 1;
--: id int4, count int8
--| 2 | 0
--| 3 | 0
--| 5 | 0
--| 6 | 0
--| 8 | 0
--| 9 | 0
select id, (select count(*) from (select u.b, f as x from v_union u join v_sub using (id)) u where u.x) from t1 order by 1;
--: id int4, count int8
--| 2 | 0
--| 3 | 0
--| 5 | 0
--| 6 | 0
--| 8 | 0
--| 9 | 0
select id, (select count(*) from v_nest where f) from t1 order by 1;
--: id int4, count int8
--| 2 | 0
--| 3 | 0
--| 5 | 0
--| 6 | 0
--| 8 | 0
--| 9 | 0
select id, (select count(*) from (select f as x from v_nest) u where u.x) from t1 order by 1;
--: id int4, count int8
--| 2 | 0
--| 3 | 0
--| 5 | 0
--| 6 | 0
--| 8 | 0
--| 9 | 0
select id, (select count(*) from (select f as x from v_nest n where n.id = t1.id) u where u.x) from t1 order by 1;
--: id int4, count int8
--| 2 | 0
--| 3 | 0
--| 5 | 0
--| 6 | 0
--| 8 | 0
--| 9 | 0
select count(*) from t1 cross join t2 where false;
--: count int8
--| 0
select t1.id, t2.id from t1 left join t2 using (id) where null::boolean;
--: id int4, id int4
select max(w.c) as d, t3.a from t1 x right join t3 on false join t4 w on true where 1 = 2 group by t3.a;
--: d text, a int4
select id, (select count(x) from (select distinct r as c, a as x from t4 q) q) from t3 order by 1;
--: id int4, count int8
--| 0 | 3
--| 2 | 3
--| 4 | 3
--| 6 | 3
--| 8 | 3
--| 10 | 3
select id, (select count(x) from (select r as c, a as x from t4 q where false) q) from t3 order by 1;
--: id int4, count int8
--| 0 | 0
--| 2 | 0
--| 4 | 0
--| 6 | 0
--| 8 | 0
--| 10 | 0
select id, (select count(x) from (select distinct r as c, a as x from t4 q where id > 2) q) from t3 order by 1;
--: id int4, count int8
--| 0 | 3
--| 2 | 3
--| 4 | 3
--| 6 | 3
--| 8 | 3
--| 10 | 3
select id, (select count(x) from (select distinct r, a as x from t4) q) from t3 order by 1;
--: id int4, count int8
--| 0 | 3
--| 2 | 3
--| 4 | 3
--| 6 | 3
--| 8 | 3
--| 10 | 3
select id, (select count(*) from (select f as x from v_nest n where n.id = t1.id) u where x) from t1 order by 1;
--: id int4, count int8
--| 2 | 0
--| 3 | 0
--| 5 | 0
--| 6 | 0
--| 8 | 0
--| 9 | 0
select id, (select count(*) from (select f as x from t2 n where n.id = t1.id) u where x) from t1 order by 1;
--: id int4, count int8
--| 2 | 1
--| 3 | 0
--| 5 | 0
--| 6 | 0
--| 8 | 0
--| 9 | 0
select id, (select count(*) from (select dm as x from t2 n where n.id = t1.id) u where x = 1) from t1 order by 1;
--: id int4, count int8
--| 2 | 0
--| 3 | 0
--| 5 | 0
--| 6 | 0
--| 8 | 0
--| 9 | 0
select id, (select count(*) from (select dm as x from t2 n where n.id = t1.id) u) from t1 order by 1;
--: id int4, count int8
--| 2 | 1
--| 3 | 1
--| 5 | 1
--| 6 | 0
--| 8 | 0
--| 9 | 0
select id, (select count(*) from (select dm as x from t2 n where n.id = 1) u where x = 1) from t1 order by 1;
--: id int4, count int8
--| 2 | 0
--| 3 | 0
--| 5 | 0
--| 6 | 1
--| 8 | 0
--| 9 | 0
select id, (select count(*) from (select dm as x from t2 n where true) u) from t1 order by 1;
--: id int4, count int8
--| 2 | 8
--| 3 | 8
--| 5 | 8
--| 6 | 8
--| 8 | 8
--| 9 | 8
select id, (select count(*) from (select dm as x from t2 n offset 0) u) from t1 order by 1;
--: id int4, count int8
--| 2 | 8
--| 3 | 8
--| 5 | 8
--| 6 | 8
--| 8 | 8
--| 9 | 8
select id, (select count(*) from (select dm as x from t2 n limit 1) u) from t1 order by 1;
--: id int4, count int8
--| 2 | 1
--| 3 | 1
--| 5 | 1
--| 6 | 1
--| 8 | 1
--| 9 | 1
select id, (select x from (select dm as x from t2 n where n.id = 1) u) from t1 order by 1;
--: id int4, x int4
--| 2 | 2
--| 3 | 3
--| 5 | 0
--| 6 | 1
--| 8 | 3
--| 9 | ~
select id, (select x from (select t1.dm as x from t2 n where n.id = 1) u) from t1 order by 1;
--: id int4, x int4
--| 2 | 2
--| 3 | 3
--| 5 | 0
--| 6 | 1
--| 8 | 3
--| 9 | ~
select id, (select count(*) from t2 n where dm = 1) from t1 order by 1;
--: id int4, count int8
--| 2 | 0
--| 3 | 0
--| 5 | 0
--| 6 | 8
--| 8 | 0
--| 9 | 0
select id from t1 where exists (select 1 from (select dm as x from t2 n where n.id = 1) u where x = 1) order by 1;
--: id int4
--| 6
select distinct on (id) t2.b as id, a as k, t2.f as a from t2 t2 where true order by 1, 2, 3;
--: id text, k int4, a bool
--| b | 2 | f
--| c | 1 | t
--| d | 0 | f
--| ~ | 1 | t
select distinct on (id) t2.b as id, a as k from t2 order by 1, 2;
--: id text, k int4
--| b | 2
--| c | 1
--| d | 0
--| ~ | 1
select distinct on (id) t2.b as id, a as k, f as a from t2 order by 1, 2;
--: id text, k int4, a bool
--| b | 2 | f
--| c | 1 | t
--| d | 0 | f
--| ~ | 1 | t
select distinct on (x) t2.b as x, a as k, f as a from t2 order by 1, 2;
--: x text, k int4, a bool
--| b | 2 | f
--| c | 1 | t
--| d | 0 | f
--| ~ | 1 | t
select t2.b as x, a as k, f as a from t2 order by 1, 2, 3;
--: x text, k int4, a bool
--| b | 2 | f
--| b | ~ | f
--| c | 1 | t
--| c | 1 | t
--| d | 0 | f
--| d | ~ | f
--| ~ | 1 | t
--| ~ | 1 | t
select t2.b as x, a as k, f as a from t2 order by x, k, a;
--: x text, k int4, a bool
--| b | 2 | f
--| b | ~ | f
--| c | 1 | t
--| c | 1 | t
--| d | 0 | f
--| d | ~ | f
--| ~ | 1 | t
--| ~ | 1 | t
select distinct t2.b as x, a as k, f as a from t2 order by 1, 2;
--: x text, k int4, a bool
--| b | 2 | f
--| b | ~ | f
--| c | 1 | t
--| d | 0 | f
--| d | ~ | f
--| ~ | 1 | t
select b as a, a as b from t2 order by 2, 1;
--: a text, b int4
--| d | 0
--| c | 1
--| c | 1
--| ~ | 1
--| ~ | 1
--| b | 2
--| b | ~
--| d | ~
select b as a, a as b, count(*) from t2 group by 2, 1 order by 2, 1;
--: a text, b int4, count int8
--| d | 0 | 1
--| c | 1 | 2
--| ~ | 1 | 2
--| b | 2 | 1
--| b | ~ | 1
--| d | ~ | 1
select extract(hour from (select v_mod.tz as id from v_mod order by 1 limit 1))::int;
--: extract int4
--| 6
select extract(hour from (select tz from t4 order by 1 limit 1))::int;
--: extract int4
--| 6
select (select tz from t4 order by 1 limit 1);
--: tz timestamptz(1)
--| 2024-03-10 06:00:00+00
select extract(hour from (select max(tz) from t4))::int;
--: extract int4
--| 9
select extract(hour from tz)::int from t4 order by 1;
--: extract int4
--| 6
--| 6
--| 7
--| 7
--| 8
--| 8
--| 9
select extract(hour from (select now() - now() + tz from t4 where id = 1))::int;
--: extract int4
--| 6
select date_trunc('day', (select tz from t4 order by tz limit 1));
--: date_trunc timestamptz
--| 2024-03-10 00:00:00+00
select to_char((select tz from t4 order by tz limit 1), 'HH24:MI');
--: to_char text
--| 06:00
select (select tz from t4 order by tz limit 1)::timestamp;
--: tz timestamp
--| 2024-03-10 06:00:00
select (select tz from t4 order by tz limit 1)::text;
--: tz text
--| 2024-03-10 06:00:00+00
select (select tz from t4 order by tz limit 1) at time zone 'Asia/Tokyo';
--: timezone timestamp
--| 2024-03-10 15:00:00
select (select ts from t4 order by ts limit 1) at time zone 'Asia/Tokyo';
--: timezone timestamptz
--| 2024-03-09 16:30:00+00
select (select tz from t4 order by tz limit 1)::date;
--: tz date
--| 2024-03-10
select (select tz from t4 order by tz limit 1)::time;
--: tz time
--| 06:00:00
select 'ok'::mood as id from t1 where false union all select m from t3 order by 1;
--: id mood
--| sad
--| sad
--| sad
--| happy
--| happy
--| happy
select m from t3 union all select 'ok'::mood as id from t1 order by 1;
--: m mood
--| sad
--| sad
--| sad
--| ok
--| ok
--| ok
--| ok
--| ok
--| ok
--| happy
--| happy
--| happy
select 'ok'::mood as id, i as x from generate_series(1, 0) s (i) union all select m, a from t3 order by 1, 2;
--: id mood, x int4
--| sad | 0
--| sad | 0
--| sad | 0
--| happy | 1
--| happy | 1
--| happy | 1
(select 'ok'::mood as id, i as x from generate_series(1, 0) s (i)) union all (select m as c, t2.id as k from t4 x, t2 w left join t1 t2 using (b)) order by 1, 2;
--: id mood, x int4
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| sad | 8
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 2
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| happy | 6
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | 3
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
--| ~ | ~
(select 'ok'::mood as id, i as x, '2024-03-10 00:00:00'::timestamp as b from generate_series(1, 0) s (i)) union all (select m as c, t2.id as k, x.ts as b from t4 x, t2 w left join t1 t2 using (b)) order by 1, 2, 3;
--: id mood, x int4, b timestamp
--| sad | 8 | 2024-03-10 01:30:00
--| sad | 8 | 2024-03-10 01:30:00
--| sad | 8 | 2024-03-10 02:15:00
--| sad | 8 | 2024-03-10 02:15:00
--| sad | 8 | 2024-03-10 03:00:00
--| sad | 8 | 2024-03-10 03:00:00
--| sad | 8 | 2024-03-10 03:45:00
--| sad | 8 | 2024-03-10 03:45:00
--| sad | 8 | 2024-03-10 04:30:00
--| sad | 8 | 2024-03-10 04:30:00
--| sad | 8 | 2024-03-10 05:15:00
--| sad | 8 | 2024-03-10 05:15:00
--| sad | 8 | 2024-03-10 06:00:00
--| sad | 8 | 2024-03-10 06:00:00
--| happy | 2 | 2024-03-10 01:30:00
--| happy | 2 | 2024-03-10 01:30:00
--| happy | 2 | 2024-03-10 02:15:00
--| happy | 2 | 2024-03-10 02:15:00
--| happy | 2 | 2024-03-10 03:00:00
--| happy | 2 | 2024-03-10 03:00:00
--| happy | 2 | 2024-03-10 03:45:00
--| happy | 2 | 2024-03-10 03:45:00
--| happy | 2 | 2024-03-10 04:30:00
--| happy | 2 | 2024-03-10 04:30:00
--| happy | 2 | 2024-03-10 05:15:00
--| happy | 2 | 2024-03-10 05:15:00
--| happy | 2 | 2024-03-10 06:00:00
--| happy | 2 | 2024-03-10 06:00:00
--| happy | 6 | 2024-03-10 01:30:00
--| happy | 6 | 2024-03-10 01:30:00
--| happy | 6 | 2024-03-10 02:15:00
--| happy | 6 | 2024-03-10 02:15:00
--| happy | 6 | 2024-03-10 03:00:00
--| happy | 6 | 2024-03-10 03:00:00
--| happy | 6 | 2024-03-10 03:45:00
--| happy | 6 | 2024-03-10 03:45:00
--| happy | 6 | 2024-03-10 04:30:00
--| happy | 6 | 2024-03-10 04:30:00
--| happy | 6 | 2024-03-10 05:15:00
--| happy | 6 | 2024-03-10 05:15:00
--| happy | 6 | 2024-03-10 06:00:00
--| happy | 6 | 2024-03-10 06:00:00
--| ~ | 3 | 2024-03-10 01:30:00
--| ~ | 3 | 2024-03-10 01:30:00
--| ~ | 3 | 2024-03-10 02:15:00
--| ~ | 3 | 2024-03-10 02:15:00
--| ~ | 3 | 2024-03-10 03:00:00
--| ~ | 3 | 2024-03-10 03:00:00
--| ~ | 3 | 2024-03-10 03:45:00
--| ~ | 3 | 2024-03-10 03:45:00
--| ~ | 3 | 2024-03-10 04:30:00
--| ~ | 3 | 2024-03-10 04:30:00
--| ~ | 3 | 2024-03-10 05:15:00
--| ~ | 3 | 2024-03-10 05:15:00
--| ~ | 3 | 2024-03-10 06:00:00
--| ~ | 3 | 2024-03-10 06:00:00
--| ~ | ~ | 2024-03-10 01:30:00
--| ~ | ~ | 2024-03-10 01:30:00
--| ~ | ~ | 2024-03-10 02:15:00
--| ~ | ~ | 2024-03-10 02:15:00
--| ~ | ~ | 2024-03-10 03:00:00
--| ~ | ~ | 2024-03-10 03:00:00
--| ~ | ~ | 2024-03-10 03:45:00
--| ~ | ~ | 2024-03-10 03:45:00
--| ~ | ~ | 2024-03-10 04:30:00
--| ~ | ~ | 2024-03-10 04:30:00
--| ~ | ~ | 2024-03-10 05:15:00
--| ~ | ~ | 2024-03-10 05:15:00
--| ~ | ~ | 2024-03-10 06:00:00
--| ~ | ~ | 2024-03-10 06:00:00
(select 1 as x, '2024-03-10 00:00:00'::timestamp as b where false) union all (select 2, x.ts as b from t4 x) order by 1, 2;
--: x int4, b timestamp
--| 2 | 2024-03-10 01:30:00
--| 2 | 2024-03-10 02:15:00
--| 2 | 2024-03-10 03:00:00
--| 2 | 2024-03-10 03:45:00
--| 2 | 2024-03-10 04:30:00
--| 2 | 2024-03-10 05:15:00
--| 2 | 2024-03-10 06:00:00
(select 1 as x, null::text as b where false) union all (select 2, x.b as b from t4 x) order by 1, 2;
--: x int4, b text
--| 2 | a
--| 2 | a
--| 2 | b
--| 2 | b
--| 2 | d
--| 2 | ~
--| 2 | ~
select tz from t4 order by 1 limit 1;
--: tz timestamptz(1)
--| 2024-03-10 06:00:00+00
select tz from t4 order by 1;
--: tz timestamptz(1)
--| 2024-03-10 06:00:00+00
--| 2024-03-10 06:30:00+00
--| 2024-03-10 07:00:00+00
--| 2024-03-10 07:30:00+00
--| 2024-03-10 08:00:00+00
--| 2024-03-10 08:30:00+00
--| 2024-03-10 09:00:00+00
select tz from t4 order by tz limit 1;
--: tz timestamptz(1)
--| 2024-03-10 06:00:00+00
select * from (select tz from t4 order by tz limit 1) q;
--: tz timestamptz(1)
--| 2024-03-10 06:00:00+00
select (select tz from t4 order by tz desc limit 1);
--: tz timestamptz(1)
--| 2024-03-10 09:00:00+00
select (select tz from t4 order by tz);
--! 21000 more than one row returned by a subquery used as an expression
select (select tz from t4 order by id limit 1);
--: tz timestamptz(1)
--| 2024-03-10 06:00:00+00
select (select tz from t4 order by tz, id limit 1);
--: tz timestamptz(1)
--| 2024-03-10 06:00:00+00
select (select ts from t4 order by ts limit 1);
--: ts timestamp(0)
--| 2024-03-10 01:30:00
select (select id from t4 order by tz limit 1);
--: id int4
--| 0
select id from t4 order by tz limit 1;
--: id int4
--| 0
select (select d from t2 order by d limit 1);
--: d date
--| 2024-03-09
select distinct on (b) b, a as k, f as a from t2 order by b, k;
--: b text, k int4, a bool
--| b | 2 | f
--| c | 1 | t
--| d | 0 | f
--| ~ | 1 | t
select distinct on (b) b, a as k, f as a from t2 order by b, t2.a;
--: b text, k int4, a bool
--| b | 2 | f
--| c | 1 | t
--| d | 0 | f
--| ~ | 1 | t
select m from t3 union select m from t3 order by 1;
--: m mood
--| sad
--| happy
select m from t3 union select m from t3 order by 1 desc limit 1;
--: m mood
--| happy
select m from t3 except select 'sad'::mood order by 1;
--: m mood
--| happy
select distinct on (b) b, a as k, f as a from t2 order by 1, 2;
--: b text, k int4, a bool
--| b | 2 | f
--| c | 1 | t
--| d | 0 | f
--| ~ | 1 | t
select distinct on (b) b, a as k from t2 order by 1, 2;
--: b text, k int4
--| b | 2
--| c | 1
--| d | 0
--| ~ | 1
select distinct on (b) b as x, a as k, f as a from t2 order by b, 2;
--: x text, k int4, a bool
--| b | 2 | f
--| c | 1 | t
--| d | 0 | f
--| ~ | 1 | t
select '10.0.0.9'::inet union select '9.0.0.1'::inet union select '10.0.0.10'::inet order by 1;
--: inet inet
--| 9.0.0.1
--| 10.0.0.9
--| 10.0.0.10
select m from t3 intersect select m from t4 order by 1;
--! 42703 column "m" does not exist
select m from t3 intersect select m from t4;
--! 42703 column "m" does not exist
select m, id from t3 except select m, id from t4 order by 1 desc nulls last, 2;
--! 42703 column "m" does not exist
select * from (select m from t3 union all select m from t3) q order by 1;
--: m mood
--| sad
--| sad
--| sad
--| sad
--| sad
--| sad
--| happy
--| happy
--| happy
--| happy
--| happy
--| happy
select * from (select m from t3 union all select m from t3 order by 1 limit 2) q;
--: m mood
--| sad
--| sad
select (select m from t3 union all select m from t3 order by 1 limit 1);
--: m mood
--| sad
select array(select m from t3 union select m from t3 order by 1);
--: array _mood
--| {sad,happy}
select b collate "C" from t1 union select b from t2 order by 1;
--: b text
--| a
--| b
--| c
--| d
--| ~
select tm from t4 union select tm from t4 order by 1;
--: tm time(0)
--| 00:10:00
--| 00:40:00
--| 01:10:00
--| 01:40:00
--| 02:10:00
--| 23:10:00
--| 23:40:00
select iv from t4 union select iv from t4 order by 1;
--: iv interval(201392127)
--| 00:00:00
--| 09:00:00
--| 18:00:00
--| 27:00:00
--| 36:00:00
--| 45:00:00
--| 54:00:00
select j from t1 union select j from t1 order by 1;
--: j jsonb
--| {"a": 0, "b": [3]}
--| {"a": 0, "b": [6]}
--| {"a": 0, "b": [9]}
--| {"a": 2, "b": [2]}
--| {"a": 2, "b": [5]}
--| ~
select arr from t1 union select arr from t1 order by 1;
--: arr _int4
--| {2,NULL,2}
--| {3,NULL,0}
--| {5,NULL,2}
--| {6,NULL,0}
--| {8,NULL,2}
--| {9,NULL,0}
select bt from t4 union select bt from t4 order by 1;
--: bt bit(4)
--| 0000
--| 0001
--| 0010
--| 0011
--| 0100
select n from t1 union select id from t1 order by 1;
--: n numeric
--| 2
--| 2.50
--| 3
--| 3.75
--| 5
--| 6
--| 6.25
--| 7.50
--| 8
--| 9
--| 10.00
--| 11.25
select d from t1 union select ts from t4 order by 1;
--: d timestamp
--| 2024-03-10 00:00:00
--| 2024-03-10 01:30:00
--| 2024-03-10 02:15:00
--| 2024-03-10 03:00:00
--| 2024-03-10 03:45:00
--| 2024-03-10 04:30:00
--| 2024-03-10 05:15:00
--| 2024-03-10 06:00:00
--| 2024-03-11 00:00:00
--| 2024-03-13 00:00:00
--| 2024-03-14 00:00:00
--| 2024-03-16 00:00:00
--| 2024-03-17 00:00:00
select (select tz from t4 order by tz desc limit 1) at time zone 'UTC', (select tz::timestamptz(0) from t4 where id = 1);
--: timezone timestamp, tz timestamptz(0)
--| 2024-03-10 09:00:00 | 2024-03-10 06:30:00+00
select max(nullif(x.k, 'a')) as a from (select ('2024-03-11'::date)::text as k, b as id from t2 where f) x;
--: a text
--| 2024-03-11
select max(nullif(x.k, 'a')) as a from (select ('2024-03-11'::date)::text as k, b as id from t2 where f) x full join t1 on x.k = t1.b;
--: a text
--| 2024-03-11
select count(nullif(x.k, 'a')) as a from (select b as k from t2 where f) x;
--: a int8
--| 2
select nullif(k, 'a') from (select count(*) as c, b as k from t2 group by b) x;
--: nullif text
--| d
--| ~
--| c
--| b
select nullif(nullif(k, 'a'), 'b') from (select count(*) as c, b as k from t2 group by b) x;
--: nullif text
--| d
--| ~
--| c
--| ~
select nullif(id, 'a') from (select count(q.a)::int as c, q.a as b, min(x.c) as id from t4 x cross join t1 q group by q.a) q;
--: nullif text
--| v0
--| v0
--| v0
--| v0
select nullif(id, 'a') from (select min(x.c) as id from t4 x group by x.a) q;
--: nullif text
--| v0
--| v0
--| v0
select nullif(nullif(nullif(q.id, 'a'), 'a'), 'a') as b from (select min(x.c) as id from t4 x group by x.a) q;
--: b text
--| v0
--| v0
--| v0
select min(3) as b from (select max(nullif(x.k, 'a')) as a from (select b as k from t2 where f) x group by rollup (x.k)) s where true having bool_or(false);
--: b int4
select max(nullif(x.k, 'a')) as a, max(coalesce(n, 0)) as c from (select ('2024-03-11'::date)::text as k, b as id from t2 where f) x full join t1 on x.k = t1.b group by rollup (n);
--: a text, c numeric
--| 2024-03-11 | 11.25
--| 2024-03-11 | 0
--| ~ | 3.75
--| ~ | 10.00
--| ~ | 2.50
--| ~ | 11.25
--| ~ | 6.25
--| ~ | 7.50
select a from (select max(nullif(b, 'a')) as a, a as c from t1 group by a) q;
--: a text
--| d
--| ~
--| c
--| d
select 1 from (select max(nullif(b, 'a')) as a, a as c from t1 group by a) q;
--: ?column? int4
--| 1
--| 1
--| 1
--| 1
select count(*) from (select max(nullif(b, 'a')) as a, a as c from t1 group by a) q;
--: count int8
--| 4
select * from t3 order by 4, 1;
--: id int4, a int4, b text, m mood, arr _int4, j jsonb, iv interval, ts timestamp, r float8, dm int4
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5
select * from t3 order by m, 1;
--: id int4, a int4, b text, m mood, arr _int4, j jsonb, iv interval, ts timestamp, r float8, dm int4
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5
select *, m from t3 order by 11, 1;
--: id int4, a int4, b text, m mood, arr _int4, j jsonb, iv interval, ts timestamp, r float8, dm int4, m mood
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | sad
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | sad
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | sad
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | happy
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | happy
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | happy
select t3.* from t3 order by 4, 1;
--: id int4, a int4, b text, m mood, arr _int4, j jsonb, iv interval, ts timestamp, r float8, dm int4
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5
select t3.*, t1.m from t1, t3 order by 11, 4, t1.id, 1;
--: id int4, a int4, b text, m mood, arr _int4, j jsonb, iv interval, ts timestamp, r float8, dm int4, m mood
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | sad
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | sad
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | sad
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | sad
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | sad
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | sad
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | ok
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | ok
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | ok
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | ok
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | ok
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | ok
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | ok
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | ok
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | ok
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | ok
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | ok
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | ok
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | happy
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | happy
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | happy
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | happy
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | happy
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | happy
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | happy
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | happy
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | happy
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | happy
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | happy
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | happy
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | ~
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | ~
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | ~
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | ~
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | ~
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | ~
select * from t3, t4 order by 4, 1, 11;
--: id int4, a int4, b text, m mood, arr _int4, j jsonb, iv interval, ts timestamp, r float8, dm int4, id int4, a int4, b varchar(8), c varchar(11), n numeric(393223), ts timestamp(0), tz timestamptz(1), iv interval(201392127), tm time(0), bt bit(4), vb varbit(6), ch bpchar(7)
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | 0 | 0 | a | v0 | 0.000 | 2024-03-10 01:30:00 | 2024-03-10 06:00:00+00 | 00:00:00 | 23:10:00 | 0000 | 0000 | x0 
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | 1 | 1 | b | v1 | 1.125 | 2024-03-10 02:15:00 | 2024-03-10 06:30:00+00 | 09:00:00 | 23:40:00 | 0001 | 0001 | x1 
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | 3 | 0 | d | v1 | 3.375 | 2024-03-10 03:45:00 | 2024-03-10 07:30:00+00 | 27:00:00 | 00:40:00 | 0011 | 0011 | x0 
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | 4 | 1 | a | v0 | 4.500 | 2024-03-10 04:30:00 | 2024-03-10 08:00:00+00 | 36:00:00 | 01:10:00 | 0100 | 0000 | x1 
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | 5 | 2 | b | v1 | 5.625 | 2024-03-10 05:15:00 | 2024-03-10 08:30:00+00 | 45:00:00 | 01:40:00 | 0000 | 0001 | x2 
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | 6 | 0 | ~ | v0 | 6.750 | 2024-03-10 06:00:00 | 2024-03-10 09:00:00+00 | 54:00:00 | 02:10:00 | 0001 | ~ | x0 
--| 0 | 0 | ~ | sad | {0,2} | [0, null] | 00:00:00 | 2024-03-10 00:00:00 | 0 | 0 | ~ | 2 | ~ | v0 | 2.250 | 2024-03-10 03:00:00 | 2024-03-10 07:00:00+00 | 18:00:00 | 00:10:00 | 0010 | ~ | x2 
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | 0 | 0 | a | v0 | 0.000 | 2024-03-10 01:30:00 | 2024-03-10 06:00:00+00 | 00:00:00 | 23:10:00 | 0000 | 0000 | x0 
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | 1 | 1 | b | v1 | 1.125 | 2024-03-10 02:15:00 | 2024-03-10 06:30:00+00 | 09:00:00 | 23:40:00 | 0001 | 0001 | x1 
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | 3 | 0 | d | v1 | 3.375 | 2024-03-10 03:45:00 | 2024-03-10 07:30:00+00 | 27:00:00 | 00:40:00 | 0011 | 0011 | x0 
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | 4 | 1 | a | v0 | 4.500 | 2024-03-10 04:30:00 | 2024-03-10 08:00:00+00 | 36:00:00 | 01:10:00 | 0100 | 0000 | x1 
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | 5 | 2 | b | v1 | 5.625 | 2024-03-10 05:15:00 | 2024-03-10 08:30:00+00 | 45:00:00 | 01:40:00 | 0000 | 0001 | x2 
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | 6 | 0 | ~ | v0 | 6.750 | 2024-03-10 06:00:00 | 2024-03-10 09:00:00+00 | 54:00:00 | 02:10:00 | 0001 | ~ | x0 
--| 4 | 0 | ~ | sad | {0,2} | [2, null] | 48:00:00 | 2024-03-11 00:00:00 | 0.5 | 2 | ~ | 2 | ~ | v0 | 2.250 | 2024-03-10 03:00:00 | 2024-03-10 07:00:00+00 | 18:00:00 | 00:10:00 | 0010 | ~ | x2 
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | 0 | 0 | a | v0 | 0.000 | 2024-03-10 01:30:00 | 2024-03-10 06:00:00+00 | 00:00:00 | 23:10:00 | 0000 | 0000 | x0 
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | 1 | 1 | b | v1 | 1.125 | 2024-03-10 02:15:00 | 2024-03-10 06:30:00+00 | 09:00:00 | 23:40:00 | 0001 | 0001 | x1 
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | 3 | 0 | d | v1 | 3.375 | 2024-03-10 03:45:00 | 2024-03-10 07:30:00+00 | 27:00:00 | 00:40:00 | 0011 | 0011 | x0 
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | 4 | 1 | a | v0 | 4.500 | 2024-03-10 04:30:00 | 2024-03-10 08:00:00+00 | 36:00:00 | 01:10:00 | 0100 | 0000 | x1 
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | 5 | 2 | b | v1 | 5.625 | 2024-03-10 05:15:00 | 2024-03-10 08:30:00+00 | 45:00:00 | 01:40:00 | 0000 | 0001 | x2 
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | 6 | 0 | ~ | v0 | 6.750 | 2024-03-10 06:00:00 | 2024-03-10 09:00:00+00 | 54:00:00 | 02:10:00 | 0001 | ~ | x0 
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | ~ | 2 | ~ | v0 | 2.250 | 2024-03-10 03:00:00 | 2024-03-10 07:00:00+00 | 18:00:00 | 00:10:00 | 0010 | ~ | x2 
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | 0 | 0 | a | v0 | 0.000 | 2024-03-10 01:30:00 | 2024-03-10 06:00:00+00 | 00:00:00 | 23:10:00 | 0000 | 0000 | x0 
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | 1 | 1 | b | v1 | 1.125 | 2024-03-10 02:15:00 | 2024-03-10 06:30:00+00 | 09:00:00 | 23:40:00 | 0001 | 0001 | x1 
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | 3 | 0 | d | v1 | 3.375 | 2024-03-10 03:45:00 | 2024-03-10 07:30:00+00 | 27:00:00 | 00:40:00 | 0011 | 0011 | x0 
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | 4 | 1 | a | v0 | 4.500 | 2024-03-10 04:30:00 | 2024-03-10 08:00:00+00 | 36:00:00 | 01:10:00 | 0100 | 0000 | x1 
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | 5 | 2 | b | v1 | 5.625 | 2024-03-10 05:15:00 | 2024-03-10 08:30:00+00 | 45:00:00 | 01:40:00 | 0000 | 0001 | x2 
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | 6 | 0 | ~ | v0 | 6.750 | 2024-03-10 06:00:00 | 2024-03-10 09:00:00+00 | 54:00:00 | 02:10:00 | 0001 | ~ | x0 
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | ~ | 2 | ~ | v0 | 2.250 | 2024-03-10 03:00:00 | 2024-03-10 07:00:00+00 | 18:00:00 | 00:10:00 | 0010 | ~ | x2 
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | 0 | 0 | a | v0 | 0.000 | 2024-03-10 01:30:00 | 2024-03-10 06:00:00+00 | 00:00:00 | 23:10:00 | 0000 | 0000 | x0 
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | 1 | 1 | b | v1 | 1.125 | 2024-03-10 02:15:00 | 2024-03-10 06:30:00+00 | 09:00:00 | 23:40:00 | 0001 | 0001 | x1 
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | 3 | 0 | d | v1 | 3.375 | 2024-03-10 03:45:00 | 2024-03-10 07:30:00+00 | 27:00:00 | 00:40:00 | 0011 | 0011 | x0 
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | 4 | 1 | a | v0 | 4.500 | 2024-03-10 04:30:00 | 2024-03-10 08:00:00+00 | 36:00:00 | 01:10:00 | 0100 | 0000 | x1 
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | 5 | 2 | b | v1 | 5.625 | 2024-03-10 05:15:00 | 2024-03-10 08:30:00+00 | 45:00:00 | 01:40:00 | 0000 | 0001 | x2 
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | 6 | 0 | ~ | v0 | 6.750 | 2024-03-10 06:00:00 | 2024-03-10 09:00:00+00 | 54:00:00 | 02:10:00 | 0001 | ~ | x0 
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | ~ | 2 | ~ | v0 | 2.250 | 2024-03-10 03:00:00 | 2024-03-10 07:00:00+00 | 18:00:00 | 00:10:00 | 0010 | ~ | x2 
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | 0 | 0 | a | v0 | 0.000 | 2024-03-10 01:30:00 | 2024-03-10 06:00:00+00 | 00:00:00 | 23:10:00 | 0000 | 0000 | x0 
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | 1 | 1 | b | v1 | 1.125 | 2024-03-10 02:15:00 | 2024-03-10 06:30:00+00 | 09:00:00 | 23:40:00 | 0001 | 0001 | x1 
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | 3 | 0 | d | v1 | 3.375 | 2024-03-10 03:45:00 | 2024-03-10 07:30:00+00 | 27:00:00 | 00:40:00 | 0011 | 0011 | x0 
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | 4 | 1 | a | v0 | 4.500 | 2024-03-10 04:30:00 | 2024-03-10 08:00:00+00 | 36:00:00 | 01:10:00 | 0100 | 0000 | x1 
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | 5 | 2 | b | v1 | 5.625 | 2024-03-10 05:15:00 | 2024-03-10 08:30:00+00 | 45:00:00 | 01:40:00 | 0000 | 0001 | x2 
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | 6 | 0 | ~ | v0 | 6.750 | 2024-03-10 06:00:00 | 2024-03-10 09:00:00+00 | 54:00:00 | 02:10:00 | 0001 | ~ | x0 
--| 10 | 1 | c1 | happy | {1,2} | [5, null] | 120:00:00 | 2024-03-12 12:00:00 | 1.25 | 5 | ~ | 2 | ~ | v0 | 2.250 | 2024-03-10 03:00:00 | 2024-03-10 07:00:00+00 | 18:00:00 | 00:10:00 | 0010 | ~ | x2 
select * from (select m, id from t3) q order by 1, 2;
--: m mood, id int4
--| sad | 0
--| sad | 4
--| sad | 8
--| happy | 2
--| happy | 6
--| happy | 10
select * from (select m, id from t3 offset 0) q order by 1, 2;
--: m mood, id int4
--| sad | 0
--| sad | 4
--| sad | 8
--| happy | 2
--| happy | 6
--| happy | 10
select * from (select m, id from t3 union all select m, id from t1) q order by 1, 2;
--: m mood, id int4
--| sad | 0
--| sad | 4
--| sad | 8
--| sad | 8
--| ok | 5
--| ok | 9
--| happy | 2
--| happy | 2
--| happy | 6
--| happy | 6
--| happy | 10
--| ~ | 3
with c as (select m, id from t3) select * from c order by 1, 2;
--: m mood, id int4
--| sad | 0
--| sad | 4
--| sad | 8
--| happy | 2
--| happy | 6
--| happy | 10
with c as materialized (select m, id from t3) select * from c order by 1, 2;
--: m mood, id int4
--| sad | 0
--| sad | 4
--| sad | 8
--| happy | 2
--| happy | 6
--| happy | 10
select distinct * from (select m from t3 offset 0) q order by 1;
--: m mood
--| sad
--| happy
select * from t3 join t1 using (id) order by 4, 1;
--: id int4, a int4, b text, m mood, arr _int4, j jsonb, iv interval, ts timestamp, r float8, dm int4, a int4, b text, n numeric(524294), f bool, d date, ts timestamp, tz timestamptz, ch bpchar(9), m mood, dm int4, arr _int4, j jsonb, iv interval, k int8, r float8
--| 8 | 0 | ~ | sad | {0,2} | [4, null] | 96:00:00 | 2024-03-12 00:00:00 | 1 | 4 | 0 | d | 10.00 | ~ | 2024-03-16 | 2024-03-10 20:00:00 | 2024-03-11 01:00:00+00 | x2    | sad | 3 | {8,NULL,2} | ~ | 2 days 08:00:00 | 80 | 4
--| 2 | 1 | c1 | happy | {1,2} | [1, null] | 24:00:00 | 2024-03-10 12:00:00 | 0.25 | 1 | 2 | c | 2.50 | ~ | 2024-03-10 | 2024-03-10 02:00:00 | 2024-03-10 07:00:00+00 | x2    | happy | 2 | {2,NULL,2} | {"a": 2, "b": [2]} | 2 days 02:00:00 | 20 | 1
--| 6 | 1 | c1 | happy | {1,2} | [3, null] | 72:00:00 | 2024-03-11 12:00:00 | 0.75 | 3 | 2 | b | 7.50 | f | 2024-03-14 | 2024-03-10 14:00:00 | 2024-03-10 19:00:00+00 | x0    | happy | 1 | {6,NULL,0} | {"a": 0, "b": [6]} | 06:00:00 | 60 | 3
select f as a, id from t2 order by t2.a, t2.id;
--: a bool, id int4
--| f | 3
--| t | 0
--| t | 2
--| t | 4
--| t | ~
--| f | 5
--| f | 1
--| f | 7
select f as a, id from t2 order by a, t2.id;
--: a bool, id int4
--| f | 1
--| f | 3
--| f | 5
--| f | 7
--| t | 0
--| t | 2
--| t | 4
--| t | ~
select f as a, count(*) from t2 group by t2.f order by a;
--: a bool, count int8
--| f | 4
--| t | 4
select b as a, a as b, count(*) from t2 group by t2.b, t2.a order by t2.a, t2.b;
--: a text, b int4, count int8
--| d | 0 | 1
--| c | 1 | 2
--| ~ | 1 | 2
--| b | 2 | 1
--| b | ~ | 1
--| d | ~ | 1
select b as a, a as b from t2 join t4 using (id) order by t2.a, t2.b;
--! 42702 column reference "b" is ambiguous
select t2.b as a, t2.a as b from t2 join t4 using (id) order by t2.a, t2.b;
--: a text, b int4
--| d | 0
--| ~ | 1
--| ~ | 1
--| b | 2
--| b | ~
select distinct b as a, a as b from t2 order by t2.a, t2.b;
--: a text, b int4
--| d | 0
--| c | 1
--| ~ | 1
--| b | 2
--| b | ~
--| d | ~
select b as a, row_number() over (order by id) as b from t2 order by t2.a, t2.id;
--: a text, b int8
--| d | 4
--| ~ | 1
--| c | 3
--| ~ | 5
--| c | 8
--| b | 6
--| b | 2
--| d | 7
select b as a, a as b from (select * from t2 offset 0) q order by q.a, q.b;
--: a text, b int4
--| d | 0
--| c | 1
--| c | 1
--| ~ | 1
--| ~ | 1
--| b | 2
--| b | ~
--| d | ~
select b as a, a as b from (select * from t2) q order by q.a, q.b;
--: a text, b int4
--| d | 0
--| c | 1
--| c | 1
--| ~ | 1
--| ~ | 1
--| b | 2
--| b | ~
--| d | ~
select -id as id, a from t2 order by t2.id;
--: id int4, a int4
--| 0 | 1
--| -1 | ~
--| -2 | 1
--| -3 | 0
--| -4 | 1
--| -5 | 2
--| -7 | ~
--| ~ | 1
select 1 from (select b as k from t2) x where k = 'a';
--: ?column? int4
select 1 from (select b as k from t2) x where k in ('a', 'b');
--: ?column? int4
--| 1
--| 1
with c as (select b as k from t2) select 1 from c where k = 'a';
--: ?column? int4
with c (k) as (select b from t2) select 1 from c where k between 'a' and 'c';
--: ?column? int4
--| 1
--| 1
--| 1
--| 1
select 1 from t2 where k = 'a';
--! 22P02 invalid input syntax for type bigint: "a"
select 1 from (select k from t2) x where k = 'a';
--! 22P02 invalid input syntax for type bigint: "a"
select ch from t2 except select ch from t1 order by 1;
--: ch bpchar(9)
--| x1   
select ch, 1 as a from t2 except select 'x2'::char(5), 1 from t1 order by 1;
--: ch bpchar(9), a int4
--| x0    | 1
--| x1    | 1
(select 'x2   '::char(5) as k union select ch from t2) except select ch from t1 order by 1;
--: k bpchar(9)
--| x1   
select max((w.tz - w.tz)) as id from t2 w except select iv from t3 where false order by 1;
--: id interval
--| 00:00:00
select string_agg((w.d)::text, ',' order by (w.d)::text) as k from t2 w group by grouping sets ((w.ch), (w.ch), ()) except select (1.25)::text from t3 where false order by 1;
--: k text
--| 2024-03-09,2024-03-09,2024-03-09,2024-03-10,2024-03-10,2024-03-10,2024-03-11,2024-03-11
--| 2024-03-09,2024-03-09,2024-03-10,2024-03-11
--| 2024-03-09,2024-03-10,2024-03-10,2024-03-11
select w.ch as y, max((w.tz - w.tz)) as id from t2 w group by grouping sets ((w.ch), (w.ch), ()) except select 'x2'::char(5), iv from t3 where false order by 1, 2;
--: y bpchar(9), id interval
--| x0    | 00:00:00
--| x1    | 00:00:00
--| ~ | 00:00:00
select w.ch as y from t2 w group by grouping sets ((w.ch), ()) except select (case when true then 'x2'::char(5) end) from t3 where false order by 1;
--: y bpchar
--| x0   
--| x1   
--| ~
select max(ch) from t1;
--: max bpchar
--| x2   
select max(ch), b from t1 group by b;
--: max bpchar, b text
--| x0    | ~
--| x2    | a
--| x2    | d
--| x0    | b
--| x2    | c
select max(ch), t1.b from t1 join t4 using (id) group by t1.b;
--! 42702 column reference "ch" is ambiguous
select max(ch) as b from t1 cross join v_dist w;
--: b bpchar
--| x2   
select case when true then 'x0'::char(5) end as y from t1;
--: y bpchar
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
select case when true then 'x0'::char(5) end as y from t1, v_agg;
--: y bpchar
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
--| x0   
select f::char(3) x, count(*) from (values (1,'a'),(2,E'a\t')) s(k,f) group by 1 order by 1;
--: x bpchar(7), count int8
--| a   | 1
--| a	  | 1
select x, count(*) from (select f::char(3) x from (values (1,'a'),(2,E'a\t')) s(k,f)) q group by x order by x;
--: x bpchar(7), count int8
--| a   | 1
--| a	  | 1
select x, count(*) from (select f::char(3) x from (values (1,'a'),(2,E'a\t')) s(k,f) offset 0) q group by x order by x;
--: x bpchar(7), count int8
--| a   | 1
--| a	  | 1
select x, count(*) from (select (select t.f from (values (1,'a'::char(3)),(2,E'a\t')) t(k, f) where t.k = s.k) x from (values (1,'a'::char(3)),(2,E'a\t')) s(k,f)) q group by x order by x;
--: x bpchar, count int8
--| a   | 1
--| a	 | 1
select x from (select (select t.f from (values (1,'a'::char(3)),(2,E'a\t')) t(k, f) where t.k = s.k) x from (values (1,'a'::char(3)),(2,E'a\t')) s(k,f)) q order by x;
--: x bpchar
--| a  
--| a	
select distinct x from (select (select t.f from (values (1,'a'::char(3)),(2,E'a\t')) t(k, f) where t.k = s.k) x from (values (1,'a'::char(3)),(2,E'a\t')) s(k,f)) q order by x;
--: x bpchar
--| a  
--| a	
select max(x), min(x) from (select (select t.f from (values (1,'a'::char(3)),(2,E'a\t')) t(k, f) where t.k = s.k) x from (values (1,'a'::char(3)),(2,E'a\t')) s(k,f)) q;
--: max bpchar, min bpchar
--| a	 | a  
select coalesce(f, 'b')::char(3) x, max(k) from (values (1,'a'),(2,E'a\t')) s(k,f) group by 1 order by 1 desc;
--: x bpchar(7), max int4
--| a	  | 2
--| a   | 1
select coalesce(m, 'ok'::mood) as b, count(*) from t3 x group by 1 order by 1 desc;
--: b mood, count int8
--| happy | 3
--| sad | 3
select t3.id, t1.id, t3.m < t1.m from t1, t3 order by 1, 2;
--: id int4, id int4, ?column? bool
--| 0 | 2 | t
--| 0 | 3 | ~
--| 0 | 5 | t
--| 0 | 6 | t
--| 0 | 8 | f
--| 0 | 9 | t
--| 2 | 2 | f
--| 2 | 3 | ~
--| 2 | 5 | f
--| 2 | 6 | f
--| 2 | 8 | f
--| 2 | 9 | f
--| 4 | 2 | t
--| 4 | 3 | ~
--| 4 | 5 | t
--| 4 | 6 | t
--| 4 | 8 | f
--| 4 | 9 | t
--| 6 | 2 | f
--| 6 | 3 | ~
--| 6 | 5 | f
--| 6 | 6 | f
--| 6 | 8 | f
--| 6 | 9 | f
--| 8 | 2 | t
--| 8 | 3 | ~
--| 8 | 5 | t
--| 8 | 6 | t
--| 8 | 8 | f
--| 8 | 9 | t
--| 10 | 2 | f
--| 10 | 3 | ~
--| 10 | 5 | f
--| 10 | 6 | f
--| 10 | 8 | f
--| 10 | 9 | f
select t3.id, t1.id, (t3.m < t1.m) is true from t1, t3 order by 1, 2;
--: id int4, id int4, ?column? bool
--| 0 | 2 | t
--| 0 | 3 | f
--| 0 | 5 | t
--| 0 | 6 | t
--| 0 | 8 | f
--| 0 | 9 | t
--| 2 | 2 | f
--| 2 | 3 | f
--| 2 | 5 | f
--| 2 | 6 | f
--| 2 | 8 | f
--| 2 | 9 | f
--| 4 | 2 | t
--| 4 | 3 | f
--| 4 | 5 | t
--| 4 | 6 | t
--| 4 | 8 | f
--| 4 | 9 | t
--| 6 | 2 | f
--| 6 | 3 | f
--| 6 | 5 | f
--| 6 | 6 | f
--| 6 | 8 | f
--| 6 | 9 | f
--| 8 | 2 | t
--| 8 | 3 | f
--| 8 | 5 | t
--| 8 | 6 | t
--| 8 | 8 | f
--| 8 | 9 | t
--| 10 | 2 | f
--| 10 | 3 | f
--| 10 | 5 | f
--| 10 | 6 | f
--| 10 | 8 | f
--| 10 | 9 | f
select t3.id, t1.id, case when t3.m < t1.m then 1 end from t1, t3 order by 1, 2;
--: id int4, id int4, case int4
--| 0 | 2 | 1
--| 0 | 3 | ~
--| 0 | 5 | 1
--| 0 | 6 | 1
--| 0 | 8 | ~
--| 0 | 9 | 1
--| 2 | 2 | ~
--| 2 | 3 | ~
--| 2 | 5 | ~
--| 2 | 6 | ~
--| 2 | 8 | ~
--| 2 | 9 | ~
--| 4 | 2 | 1
--| 4 | 3 | ~
--| 4 | 5 | 1
--| 4 | 6 | 1
--| 4 | 8 | ~
--| 4 | 9 | 1
--| 6 | 2 | ~
--| 6 | 3 | ~
--| 6 | 5 | ~
--| 6 | 6 | ~
--| 6 | 8 | ~
--| 6 | 9 | ~
--| 8 | 2 | 1
--| 8 | 3 | ~
--| 8 | 5 | 1
--| 8 | 6 | 1
--| 8 | 8 | ~
--| 8 | 9 | 1
--| 10 | 2 | ~
--| 10 | 3 | ~
--| 10 | 5 | ~
--| 10 | 6 | ~
--| 10 | 8 | ~
--| 10 | 9 | ~
select t3.id, t1.id, case when ((t3.m < t1.m) is true) then 1 end from t1, t3 order by 1, 2;
--: id int4, id int4, case int4
--| 0 | 2 | 1
--| 0 | 3 | ~
--| 0 | 5 | 1
--| 0 | 6 | 1
--| 0 | 8 | ~
--| 0 | 9 | 1
--| 2 | 2 | ~
--| 2 | 3 | ~
--| 2 | 5 | ~
--| 2 | 6 | ~
--| 2 | 8 | ~
--| 2 | 9 | ~
--| 4 | 2 | 1
--| 4 | 3 | ~
--| 4 | 5 | 1
--| 4 | 6 | 1
--| 4 | 8 | ~
--| 4 | 9 | 1
--| 6 | 2 | ~
--| 6 | 3 | ~
--| 6 | 5 | ~
--| 6 | 6 | ~
--| 6 | 8 | ~
--| 6 | 9 | ~
--| 8 | 2 | 1
--| 8 | 3 | ~
--| 8 | 5 | 1
--| 8 | 6 | 1
--| 8 | 8 | ~
--| 8 | 9 | 1
--| 10 | 2 | ~
--| 10 | 3 | ~
--| 10 | 5 | ~
--| 10 | 6 | ~
--| 10 | 8 | ~
--| 10 | 9 | ~
select count(*) from t1, t3 where t3.m < t1.m;
--: count int8
--| 12
select count(*) from t1, t3 where (t3.m < t1.m) is true;
--: count int8
--| 12
select id, (m < 'happy') is true from t3 order by 1;
--: id int4, ?column? bool
--| 0 | t
--| 2 | f
--| 4 | t
--| 6 | f
--| 8 | t
--| 10 | f
select id, (m < 'happy') is not false, not (m < 'happy') from t3 order by 1;
--: id int4, ?column? bool, ?column? bool
--| 0 | t | f
--| 2 | f | t
--| 4 | t | f
--| 6 | f | t
--| 8 | t | f
--| 10 | f | t
select id from t3 where (m < 'happy') is not true order by 1;
--: id int4
--| 2
--| 6
--| 10
select count(*) filter (where (m < 'happy') is true) from t3;
--: count int8
--| 3
select id, coalesce(m < 'happy', false), (m > 'ok') is null from t1 order by 1;
--: id int4, coalesce bool, ?column? bool
--| 2 | f | f
--| 3 | f | t
--| 5 | t | f
--| 6 | f | f
--| 8 | t | f
--| 9 | t | f
select case m < 'happy' when true then 1 else 0 end, greatest(m, 'ok'), least(m, 'happy') from t1 order by 1, 2, 3;
--: case int4, greatest mood, least mood
--| 0 | ok | happy
--| 0 | happy | happy
--| 0 | happy | happy
--| 1 | ok | sad
--| 1 | ok | ok
--| 1 | ok | ok
select array[m < 'happy'], row(m < 'happy')::text from t1 order by 1, 2;
--: array _bool, row text
--| {f} | (f)
--| {f} | (f)
--| {t} | (t)
--| {t} | (t)
--| {t} | (t)
--| {NULL} | ()
select a as x, array_agg(dm order by dm) as a from t1 where a is null group by a;
--: x int4, a _small
--| ~ | {3}
select part.a as x, array_agg(dm order by dm) as a from part right join t1 on part.a = t1.id group by cube (part.a) order by 1, 2;
--: x int4, a _small
--| 2 | {2,2}
--| ~ | {0,1,2,2,3,3,NULL}
--| ~ | {0,1,3,3,NULL}
select array_agg(dm) from t1 where false;
--: array_agg _small
--| ~
select part.a as x, array_agg(dm order by dm) as a from part right join t1 on part.a = t1.id where n > 100 group by cube (part.a) order by 1, 2;
--: x int4, a _small
--| ~ | ~
select count(*) filter (where m < 'happy') from t3;
--: count int8
--| 3
select sum(id) filter (where m < 'happy') over (order by id) from t3 order by 1;
--: sum int8
--| 0
--| 0
--| 4
--| 4
--| 12
--| 12
select array_agg(id order by id) filter (where m > 'sad') from t3;
--: array_agg _int4
--| {2,6,10}
select (array[m < 'happy', m > 'ok'])[1] from t3 order by 1;
--: array bool
--| f
--| f
--| f
--| t
--| t
--| t
select (array_agg(m order by m))[1] from t3;
--: array_agg mood
--| sad
select id from t3 where (case when m < 'happy' then true end) is true order by 1;
--: id int4
--| 0
--| 4
--| 8
select count(*) from t3 group by (m < 'happy') is true order by 1;
--: count int8
--| 3
--| 3
select count(*) from t3 x join t1 y on (x.m < y.m) is true;
--: count int8
--| 12
select count(*) from t3 x left join t1 y on (x.m < y.m) is not false;
--: count int8
--| 18
select m, count(*) from t3 group by m having (m < 'happy') is true;
--: m mood, count int8
--| sad | 3
select exists (select 1 from t1 where (t1.m < t3.m) is true) from t3 order by 1;
--: exists bool
--| f
--| f
--| f
--| t
--| t
--| t
select (('10.0.0.9'::inet < '10.0.0.10'::inet) is true);
--: ?column? bool
--| t
select count(*) from t3 group by m < 'happy' order by 1;
--: count int8
--| 3
--| 3
select m < 'happy' as b, count(*) from t3 group by m < 'happy' order by 1;
--: b bool, count int8
--| f | 3
--| t | 3
select m < 'happy' as b, count(*) from t3 group by 1 order by 1;
--: b bool, count int8
--| f | 3
--| t | 3
select coalesce(m, 'ok') as b, count(*) from t1 group by coalesce(m, 'ok') order by 1;
--: b mood, count int8
--| sad | 1
--| ok | 3
--| happy | 2
select greatest(m, 'ok') as b, count(*) from t1 group by greatest(m, 'ok') order by 1;
--: b mood, count int8
--| ok | 4
--| happy | 2
select greatest(m, 'ok') as b, count(*) from t1 group by greatest(m, 'ok') order by greatest(m, 'ok') desc;
--: b mood, count int8
--| happy | 2
--| ok | 4
select m, m > 'sad' as g, count(*) from t1 group by grouping sets ((m, m > 'sad'), (m > 'sad')) order by 2, 1;
--: m mood, g bool, count int8
--| sad | f | 1
--| ~ | f | 1
--| ok | t | 2
--| happy | t | 2
--| ~ | t | 4
--| ~ | ~ | 1
--| ~ | ~ | 1
select (m = 'sad')::int as b, count(*) from t1 group by (m = 'sad')::int order by 1;
--: b int4, count int8
--| 0 | 4
--| 1 | 1
--| ~ | 1
select case when m < 'happy' then 'x' else 'y' end as b, count(*) from t1 group by case when m < 'happy' then 'x' else 'y' end order by 1;
--: b text, count int8
--| x | 3
--| y | 3
