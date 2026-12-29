# What the catalogue functions print of a table, an index, a trigger, a rule
# or a routine in a schema that is not `public`, on the path and off it.
SET search_path = sqd, public
create table t(id int primary key, a text unique, b int, n numeric check (n > 0))
create index ti on t(b) where b > 1
create index tj on t(lower(a))
create function f(x int) returns int language sql immutable as 'select x + 1'
create function tf() returns trigger language plpgsql as 'begin return new; end'
create trigger tr before insert on t for each row execute function tf()
create trigger tr2 after update of a, b on t for each row when (old.a is distinct from new.a) execute function tf()
create view v as select id, a from t where b > 1
create rule ru as on insert to t where new.b = 7 do also select 1
create rule ru2 as on delete to t do instead nothing
create table k(id int primary key, tid int references t(id) on delete cascade, foreign key (tid) references t)
create sequence sq
create type en as enum ('a','b')
create table e(x en, y en[] default '{a}', z int default nextval('sq'))
create statistics st on a, b from t
create policy po on t using (b > 1)
select indexname, tablename, indexdef from pg_indexes where schemaname='sqd' and indexname ~ '^t[ij]|^t_' order by 1
select pg_get_indexdef('ti'::regclass), pg_get_indexdef('ti'::regclass, 0, true), pg_get_indexdef('t_pkey'::regclass), pg_get_indexdef('t_a_key'::regclass)
select pg_get_triggerdef(oid), pg_get_triggerdef(oid, true) from pg_trigger where tgname in ('tr','tr2') order by tgname
select pg_get_functiondef('f(int)'::regprocedure)
select pg_get_functiondef('tf()'::regprocedure)
select pg_get_viewdef('v'::regclass), pg_get_viewdef('v'::regclass, true)
select pg_get_ruledef(oid), pg_get_ruledef(oid, true) from pg_rewrite where rulename in ('ru','ru2') order by rulename
select conname, pg_get_constraintdef(oid), pg_get_constraintdef(oid, true) from pg_constraint where conrelid in ('t'::regclass,'k'::regclass) order by 1
select pg_get_expr(adbin, adrelid) from pg_attrdef where adrelid = 'e'::regclass order by adnum
select pg_get_statisticsobjdef(oid) from pg_statistic_ext where stxname='st'
select tablename, policyname, qual from pg_policies where policyname='po'
select viewname, definition from pg_views where viewname='v'
select rulename, tablename, definition from pg_rules where rulename in ('ru','ru2') order by 1
select format_type(atttypid, atttypmod) from pg_attribute where attrelid='e'::regclass and attnum>0 order by attnum
select 't'::regclass, 'f(int)'::regprocedure, 'en'::regtype, 'sq'::regclass
select column_name, data_type, udt_name, column_default from information_schema.columns where table_name='e' order by ordinal_position
select tgname, tgrelid::regclass, tgfoid::regproc from pg_trigger where tgname in ('tr','tr2') order by 1
select trigger_name, event_manipulation, event_object_table, action_statement from information_schema.triggers where trigger_name in ('tr','tr2') order by 1,2
set search_path = public
select pg_get_indexdef(oid), pg_get_indexdef(oid, 0, true) from pg_class where relname in ('ti','tj') and relkind='i' order by 1
select pg_get_triggerdef(oid), pg_get_triggerdef(oid, true) from pg_trigger where tgname in ('tr','tr2') order by tgname
select conname, pg_get_constraintdef(oid) from pg_constraint where conname ~ '^k_' order by 1
select pg_get_viewdef(oid) from pg_class where relname='v'
select pg_get_ruledef(oid) from pg_rewrite where rulename in ('ru','ru2') order by rulename
select pg_get_statisticsobjdef(oid) from pg_statistic_ext where stxname='st'
select pg_get_functiondef(oid) from pg_proc where proname in ('f','tf') order by proname
select tgrelid::regclass, tgfoid::regproc, tgfoid::regprocedure from pg_trigger where tgname='tr'
select pg_get_expr(adbin, adrelid) from pg_attrdef d join pg_class c on c.oid=d.adrelid where c.relname='e' order by adnum
select format_type(a.atttypid, a.atttypmod) from pg_attribute a join pg_class c on c.oid=a.attrelid where c.relname='e' and attnum>0 order by attnum
select trigger_name, event_object_table, action_statement from information_schema.triggers where trigger_name in ('tr','tr2') order by 1,2
# Leave nothing for the next corpus's catalogue reads to find.
set search_path = public
set client_min_messages = warning
drop schema if exists sqd cascade
