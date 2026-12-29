# A quoted literal against a column is read as the column's type: other
# spellings of one value (`10:00`, an upper-case uuid, `24 hours`) match.
SET search_path = lct, public
create type mood as enum ('sad','ok','happy')
create table l(id int primary key, tm time, tt timetz, iv interval, u uuid, i inet, c cidr, m macaddr, m8 macaddr8, b bit(4), vb varbit, mo mood, r int4range, tr tsrange, nr numrange, tv tsvector, d date, mon money, by bytea, nm name, bp char(5), vc varchar(5), n numeric, js jsonb, ch "char", mr int4multirange, xid xid, ls pg_lsn)
insert into l values (1,'10:00','10:00+01','1 day','a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11','10.0.0.1','10.0.0.0/8','08:00:2b:01:02:03','08:00:2b:01:02:03:04:05','1010','101','sad','[1,5)','[2020-01-01,2020-02-01)','[1.0,2.0]','a b','2020-01-01',1.5,'\x01','n1','ab','cd',1.50,'{"a":1}','x','{[1,3)}','5','0/16')
insert into l values (2,'9:00','9:00+00','2 hours','b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11','9.0.0.1/24','9.0.0.0/8','08:00:2b:01:02:04','08:00:2b:01:02:03:04:06','1011','1010','happy','[2,5)','[2020-01-02,2020-02-01)','[1.0,2.0)','b','2020-01-02',2.5,'\x02','n2','abc','cde',2.50,'{"a":2}','y','{[2,3)}','6','0/17')
select id from l where tm = '10:00'
select id from l where tm = '10:00:00.000'
select id from l where tm = '10 AM'
select id from l where tm > '9:30' order by id
select id from l where tm < '9:30' order by id
select id from l where tm <> '10:00' order by id
select id from l where tm between '9:00' and '9:59'
select id from l where tm in ('10:00','11:00')
select id from l where tm = any('{10:00,11:00}')
select id from l where tm not in ('10:00','11:00')
select id from l where '10:00' = tm
select id from l where tm = time '10:00'
select id from l where tm > interval '9:30'
select id from l where tm = ('10:00'::text)::time
select id from l where tm is distinct from '10:00'
select id from l where tt = '10:00+01'
select id from l where tt = '09:00+00'
select id from l where tt < '09:30+00' order by id
select id from l where tt > '09:00+00' order by id
select id from l where tt in ('10:00+01')
select id from l where iv = '24 hours'
select id from l where iv < '1 day'
select id from l where iv > '23 hours'
select id from l where iv <= '1 month' order by id
select id from l where iv <> '24:00' order by id
select id from l where iv in ('24:00','3 days')
select id from l where iv between '1 hour' and '3 hours'
select id from l where iv = interval '24 hours'
select id from l order by iv
select id from l order by tt
select id from l order by tm
select max(iv), min(iv), max(tt), min(tt), max(tm), min(tm) from l
select id from l where u = 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'
select id from l where u = '{a0eebc999c0b4ef8bb6d6bb9bd380a11}'
select id from l where u in ('A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11')
select id from l where u > 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'
select id from l where i = '10.0.0.1/32'
select id from l where i > '9.0.0.1/24'
select id from l where i < '10.0.0.1' order by id
select id from l where c = '10/8'
select id from l where c > '9.0.0.0/8'
select id from l order by i
select id from l where m = '08002b010203'
select id from l where m = '08-00-2B-01-02-03'
select id from l where m > '08-00-2B-01-02-03'
select id from l where m8 = '08002b0102030405'
select id from l where b = B'1010'
select id from l where b = '1010'
select id from l where b > '1010'
select id from l where vb > '101'
select id from l where mo > 'sad'
select id from l where mo = 'sad'
select id from l where mo < 'happy' order by id
select id from l order by mo desc
select id from l where r = '[1,4]'
select id from l where r = '[1, 5)'
select id from l where r > '[1,5)'
select id from l where tr = '["2020-01-01 00:00","2020-02-01 00:00")'
select id from l where nr = '[1.0,2.0]'
select id from l where nr = '[1,2]'
select id from l where nr < '[1,2]'
select id from l where tv = 'b a'
select id from l where d = 'Jan 1 2020'
select id from l where d = '20200101'
select id from l where d > 'Jan 1 2020'
select id from l where mon = '$1.50'
select id from l where by = '\001'
select id from l where nm = 'n1'
select id from l where bp = 'ab'
select id from l where bp = 'ab   '
select id from l where vc = 'cd '
select id from l where n = '1.5'
select id from l where js = '{ "a" : 1.0 }'
select id from l where ch = 'x'
select id from l where mr = '{[1,2]}'
select id from l where mr > '{[1,2]}'
select id from l where ls = '0/016'
select id from l where ls > '0/16'
update l set n = 9 where tm = '10:00'
update l set n = 9 where iv = '24 hours'
delete from l where u = 'B0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'
select count(*) from l
create index on l(tm)
create index on l(iv)
create index on l(u)
create index on l(tt)
select id from l where tm = '10:00'
select id from l where iv = '24 hours'
select id from l where u = 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'
select id from l where tt = '09:00+00'
create unique index iu on l(iv)
insert into l(id, iv) values (3, '24 hours')
create unique index iut on l(tm)
insert into l(id, tm) values (4, '10:00:00')
create unique index iutt on l(tt)
insert into l(id, tt) values (5, '10:00:00+01')
insert into l(id, tt) values (6, '09:00:00+00')
select id from l where id > 1 order by id
SET search_path = public
# Leave nothing for the next corpus's catalogue reads to find.
set search_path = public
set client_min_messages = warning
drop schema if exists lct cascade
