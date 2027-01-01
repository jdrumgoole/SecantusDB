-- WITH items that write.
create table pa (id int primary key, v int);
create table ch (id int primary key, pid int references pa (id) on delete cascade);
with p as (insert into pa values (1, 10), (2, 20) returning id) insert into ch select id * 10, id from p;
select * from ch order by 1;
--: id int4, pid int4
--| 10 | 1
--| 20 | 2
with p as (insert into pa values (3, 10) returning id), c as (insert into ch select id * 10, id from p returning *) select (select count(*) from pa), (select count(*) from ch), (select count(*) from c);
--: count int8, count int8, count int8
--| 2 | 2 | 1
with d as (delete from pa where id = 1 returning *) select (select count(*) from pa), (select count(*) from ch), (select count(*) from d);
--: count int8, count int8, count int8
--| 3 | 3 | 1
select * from ch order by 1;
--: id int4, pid int4
--| 20 | 2
--| 30 | 3
with d as (delete from pa where id = 2 returning *) insert into pa select * from d;
select * from pa order by 1;
--: id int4, v int4
--| 2 | 20
--| 3 | 10
with d as (delete from ch returning *) insert into ch select id, pid from d;
select * from ch order by 1;
--: id int4, pid int4
--| 30 | 3
with u as (update pa set v = v + 1 returning *) select pa.v, u.v from pa join u using (id) order by 1;
--: v int4, v int4
--| 10 | 11
--| 20 | 21
with u as (update pa set v = v + 1 returning *) update pa set v = pa.v + 100 from u where pa.id = u.id;
select * from pa order by 1;
--: id int4, v int4
--| 2 | 22
--| 3 | 12
with a as (insert into pa values (7, 7) returning id), b as (insert into pa select 8, count(*) from pa returning *) select * from b;
--: id int4, v int4
--| 8 | 2
select * from pa order by 1;
--: id int4, v int4
--| 2 | 22
--| 3 | 12
--| 7 | 7
--| 8 | 2
with a as (delete from pa where id = 7 returning id), b as (delete from pa where id = 7 returning id) select (select count(*) from a), (select count(*) from b);
--: count int8, count int8
--| 1 | 0
select * from pa order by 1;
--: id int4, v int4
--| 2 | 22
--| 3 | 12
--| 8 | 2
with a as (delete from pa where id = 8 returning id), b as (update pa set v = 1 where id = 8 returning id) select (select count(*) from a), (select count(*) from b);
--: count int8, count int8
--| 1 | 0
select * from pa order by 1;
--: id int4, v int4
--| 2 | 22
--| 3 | 12
with a as (update pa set v = 5 where id = 3 returning id), b as (delete from pa where id = 3 returning id) select (select count(*) from a), (select count(*) from b);
--: count int8, count int8
--| 1 | 0
select * from pa order by 1;
--: id int4, v int4
--| 2 | 22
--| 3 | 5
begin;
insert into pa values (20, 1);
with a as (delete from pa where id = 20 returning id) select count(*) from pa where id = 20;
--: count int8
--| 1
select count(*) from pa where id = 20;
--: count int8
--| 0
with a as (insert into pa values (21, 1) returning id) select count(*) from pa where id = 21;
--: count int8
--| 0
select count(*) from pa where id = 21;
--: count int8
--| 1
savepoint s;
with a as (delete from pa returning id) select count(*) from pa;
--: count int8
--| 3
rollback to s;
select count(*) from pa;
--: count int8
--| 3
with a as (update pa set v = 0 returning id) select sum(v) from pa;
--: sum int8
--| 28
select sum(v) from pa;
--: sum int8
--| 0
commit;
select * from pa order by 1;
--: id int4, v int4
--| 2 | 0
--| 3 | 0
--| 21 | 0
with a as (insert into pa values (20, 2) on conflict (id) do update set v = excluded.v returning *) select a.v, pa.v from a join pa using (id);
--: v int4, v int4
with a as (insert into pa values (30, 2) returning *), b as (insert into pa values (30, 3) returning *) select * from a, b;
--! 23505 duplicate key value violates unique constraint "pa_pkey"
with a as (insert into pa values (30, 2) returning *) insert into pa values (30, 3);
--! 23505 duplicate key value violates unique constraint "pa_pkey"
select * from pa order by 1;
--: id int4, v int4
--| 2 | 0
--| 3 | 0
--| 20 | 2
--| 21 | 0
with a as (insert into pa values (40, 2) returning *) insert into pa values (40, 3) on conflict do nothing;
--! 23505 duplicate key value violates unique constraint "pa_pkey"
with a as (insert into pa values (41, 2) returning *) insert into pa values (41, 3) on conflict (id) do update set v = 9;
--! 23505 duplicate key value violates unique constraint "pa_pkey"
with a as (insert into pa values (42, 2) returning *) select exists (select from pa where id = 42), (select v from pa where id = 42), exists (select from a where id = 42);
--: exists bool, v int4, exists bool
--| f | ~ | t
with a as (delete from pa where id > 20 returning *) select count(*) from pa where id in (select id from a);
--: count int8
--| 2
select * from pa order by 1;
--: id int4, v int4
--| 2 | 0
--| 3 | 0
--| 20 | 2
create function mk(i int) returns int language sql as 'insert into pa values (i, i) returning id';
with a as (select mk(50) as x) select x, (select count(*) from pa where id = 50) from a;
--: x int4, count int8
--| 50 | 0
insert into ch select 500, mk(51);
select * from ch order by 1;
--: id int4, pid int4
--| 30 | 3
--| 500 | 51
with a as (insert into pa values (60, 1) returning id) select id, mk(61), (select count(*) from pa where id >= 60) from a;
--: id int4, mk int4, count int8
--| 60 | 61 | 0
with a as materialized (select count(*) n from pa), b as (insert into pa values (70, 1) returning id) select n, (select count(*) from pa) from a, b;
--: n int8, count int8
--| 7 | 7
with b as (insert into pa values (71, 1) returning id), a as (select count(*) n from pa) select n, (select count(*) from pa) from a, b;
--: n int8, count int8
--| 8 | 8
with b as (update pa set id = id + 1000 where id = 71 returning id) select id from pa where id in (71, 1071);
--: id int4
--| 71
with b as (insert into pa values (80, 1)) delete from pa where id = 80;
select * from pa order by 1;
--: id int4, v int4
--| 2 | 0
--| 3 | 0
--| 20 | 2
--| 50 | 50
--| 51 | 51
--| 60 | 1
--| 61 | 61
--| 70 | 1
--| 80 | 1
--| 1071 | 1
with b as (insert into pa values (81, 1)) update pa set v = -1;
select * from pa order by 1;
--: id int4, v int4
--| 2 | -1
--| 3 | -1
--| 20 | -1
--| 50 | -1
--| 51 | -1
--| 60 | -1
--| 61 | -1
--| 70 | -1
--| 80 | -1
--| 81 | 1
--| 1071 | -1
with b as (insert into pa values (82, 1)) select max(id) from pa;
--: max int4
--| 1071
with b as (insert into pa values (83, 1)) select id from pa order by id desc limit 1;
--: id int4
--| 1071
