# A constant in the WHERE of a two-table join is read as its column's type.
set search_path = jcn
create table e(a int, c char(3), t text[])
create table k(a int, c char(3), t text[])
insert into e values(1,'ab','{ab}'),(2,'x',null)
insert into k values(1,'ab','{ab}'),(2,'y',null)
select e.a from e join k on e.a = k.a where k.c = 'ab '::char(3)
select e.a from e join k on e.a = k.a where k.c = 'ab'::char(3)
select e.a from e join k on e.a = k.a where k.c = 'ab'::char(2)
select e.a from e join k on e.a = k.a where k.c = 'ab '
select e.a from e join k on e.a = k.a where k.c = 'ab '::text
select e.a from e join k on e.a = k.a where k.c = 'ab '::varchar
select e.a from e join k on e.a = k.a where k.c <> 'ab '::char(3)
select e.a from e join k on e.a = k.a where 'ab '::char(3) = k.c
select e.a from e join k on e.a = k.a where e.a = '1'
select e.a from e join k on e.a = k.a where e.t = '{ab}'
select e.a from e join k on e.a = k.a where e.t = '{ab}'::text[]
select e.a from e join k on e.a = k.a where e.t <> '{x}' order by 1
