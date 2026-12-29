# An outer column that a subquery uses as a subscript.
SET search_path = sqs, public
create table a(id int primary key, x int[])
insert into a values (1,'{5,6,7}')
create table ia(id int primary key, k int2vector)
insert into ia values (1,'1 2')
select (select a.x[s] from a where id=1) from generate_series(1,3) s
select (select a.x[g.s] from a where id=1) from generate_series(1,3) g(s)
select (select a.x[t.id] from a) from ia t
select (select x[s] from a where id=1) from generate_series(1,3) as s
select (select s from a where id=1) from generate_series(1,3) as s
select (select x[1] from a where id=s) from generate_series(1,3) as s
select (select a.attname from pg_attribute a where a.attrelid=i.indrelid and a.attnum=i.indkey[s]) from pg_index i, generate_series(0,0) s where i.indrelid='a'::regclass
select array(select a.attname from pg_attribute a where a.attrelid=i.indrelid and a.attnum=i.indkey[s]) from pg_index i, generate_subscripts(i.indkey,1) s where i.indrelid='a'::regclass
select (select oc.opcname from pg_opclass oc where oc.oid = i.indclass[s]) from pg_index i, generate_subscripts(i.indkey,1) s where i.indrelid='a'::regclass
SET search_path = public
SET search_path = sqs1, public
create table a(id int primary key, x int[])
insert into a values (1,'{5,6,7}')
select (select s) from a, generate_series(1,3) s
select (select a2.id from a a2 where a2.id=s) from a, generate_series(1,3) s
select (select a2.id from a a2 where a2.id=a.x[s]) from a, generate_series(1,3) s
select (select a2.id from a a2 where a2.id=a.x[1]) from a, generate_series(1,3) s
select (select a2.x[s] from a a2) from a, generate_series(1,3) s
select (select a2.x[s] from a a2 where a2.id=a.id) from a, generate_series(1,3) s
select (select a.x[s] from a a2 where a2.id=a.id) from a, generate_series(1,3) s
select a.x[s] from a, generate_series(1,3) s
SET search_path = public
# Leave nothing for the next corpus's catalogue reads to find.
set search_path = public
set client_min_messages = warning
drop schema if exists sqs cascade
drop schema if exists sqs1 cascade
