-- Owned sequences, and DEFERRABLE constraints.
create table o1 (id int primary key, v int);
create sequence oq owned by o1.v;
drop table o1;
select relname from pg_class where relname in ('oq','o1') order by 1;
--: relname name
create table o2 (id serial, g int generated always as identity, w int);
create sequence oq2 owned by o2.w;
alter table o2 drop column w;
alter table o2 drop column id;
alter table o2 drop column g;
select relname, relkind from pg_class where relname like 'o2%' or relname = 'oq2' order by 1;
--: relname name, relkind char
--| o2 | r
create sequence o2_id_seq;
create table o3 (id serial, w int);
create table o4 (id int default nextval('o3_id_seq'));
alter table o3 drop column id;
--! 2BP01 cannot drop column id of table o3 because other objects depend on it
alter table o3 drop column id cascade;
select relname from pg_class where relname like 'o3%' order by 1;
--: relname name
--| o3
select column_default from information_schema.columns where table_name = 'o4';
--: column_default varchar
--| ~
drop sequence o3_id_seq;
--! 42P01 sequence "o3_id_seq" does not exist
create table o5 (id serial, w int);
alter sequence o5_id_seq owned by none;
alter table o5 drop column id;
select relname from pg_class where relname like 'o5%' order by 1;
--: relname name
--| o5
--| o5_id_seq
begin;
create table o6 (id serial, w int);
alter table o6 drop column id;
select relname from pg_class where relname like 'o6%' order by 1;
--: relname name
--| o6
rollback;
create table o7 (id serial, w int);
begin;
alter table o7 drop column id;
rollback;
insert into o7 (w) values (1) returning *;
--: id int4, w int4
--| 1 | 1
create table di2 (a int unique deferrable, b int unique);
insert into di2 values (1,1) on conflict (a) do nothing;
--! 55000 ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters
insert into di2 values (1,1) on conflict on constraint di2_a_key do nothing;
--! 55000 ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters
insert into di2 values (1,1) on conflict (b) do nothing;
insert into di2 values (1,1) on conflict do nothing;
--! 55000 ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters
insert into di2 values (1,2) on conflict do nothing;
--! 55000 ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters
create table di3 (a int references di2(a));
--! 55000 cannot use a deferrable unique constraint for referenced table "di2"
create table di4 (a int references di2(b));
create table di5 (a int primary key deferrable);
create table di6 (a int references di5);
--! 55000 cannot use a deferrable primary key for referenced table "di5"
create table di7 (a int references di5(a));
--! 55000 cannot use a deferrable unique constraint for referenced table "di5"
insert into di5 values (1) on conflict (a) do update set a = 2;
--! 55000 ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters
insert into di5 values (1) on conflict do nothing;
--! 55000 ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters
create table di8 (a int, exclude using btree (a with =) deferrable);
insert into di8 values (1) on conflict do nothing;
--! 55000 ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters
select * from di2;
--: a int4, b int4
--| 1 | 1
