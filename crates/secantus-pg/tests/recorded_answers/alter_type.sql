-- ALTER COLUMN TYPE of a column a view reads, and a join that keeps no row.
create table u (id int primary key, a int, b text, c int default 7);
create view v as select id, a from u;
alter table u alter column a type bigint;
--! 0A000 cannot alter type of a column used by a view or rule
alter table u alter column b type varchar(9);
alter table u alter column a type int;
--! 0A000 cannot alter type of a column used by a view or rule
create view v2 as select count(*) from u where c = 1;
alter table u alter column c type bigint;
--! 0A000 cannot alter type of a column used by a view or rule
create table u2 (id int, a int);
create view v3 as select * from u2;
alter table u2 alter column id type bigint;
--! 0A000 cannot alter type of a column used by a view or rule
select * from v;
--: id int4, a int4
create table u3 (id int, a int);
create view v4 as select x.a from u3 x;
alter table u3 alter column id type bigint;
alter table u3 alter column a type bigint;
--! 0A000 cannot alter type of a column used by a view or rule
alter table u3 alter column a set data type text;
--! 0A000 cannot alter type of a column used by a view or rule
create table big as select i as id, i % 7 as a from generate_series(1, 2000) i;
select count(*) from big x, big y, big z where false;
--: count int8
--| 0
select count(*) from big x cross join big y cross join big z where x.a = 1 and null::boolean;
--: count int8
--| 0
select x.id, y.id from big x left join big y on true cross join big z where false;
--: id int4, id int4
select count(*) from (select id from big offset 0) x, (select id from big offset 0) y, big z where false;
--: count int8
--| 0
select count(*) from big x full join big y on x.id = y.id where false;
--: count int8
--| 0
