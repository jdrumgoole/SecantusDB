# Joins of a large table with a side its own WHERE leaves small: the large
# table's rows are found by the small side's keys, and must be the rows a read of
# the whole table gives.
set search_path = jbk
create table cust(id int primary key, name text, region int, code varchar(10) unique);
create table ord(id bigint primary key, cust_id int, at timestamp, code text, u uuid, d date);
create table item(ord_id bigint, line int, sku text, qty int, primary key(ord_id,line));
create table sku(sku text primary key, price numeric, tz timestamptz);
create table ev(at timestamp primary key, what text);
create table small(id int primary key, c int);
insert into cust select i,'c'||i,i%50,'k'||i from generate_series(1,3000) i;
insert into ord select i, case when i%11=0 then null else i*7%3300 end, timestamp '2026-01-01'+i*interval '1 second'+(i%3)*interval '5 microseconds', 'k'||(i*3%3300), md5(i::text)::uuid, date '2026-01-01'+i%400 from generate_series(1,5000) i;
insert into item select i%4000+1, i/4000, 's'||i%2500, i%9 from generate_series(1,12000) i;
insert into sku select 's'||i, i*1.5, timestamptz '2026-01-01+00'+i*interval '1 hour' from generate_series(1,2200) i;
insert into ev select timestamp '2026-01-01'+i*interval '1 second'+(i%2)*interval '5 microseconds','e'||i from generate_series(1,3000) i;
insert into small select i, i*100 from generate_series(1,20) i;
create index on ord(cust_id); create index on ord(at); create index on ord(code); create index on item(sku); create index on ord(d); create index on ord(u);
analyze;
select o.id,c.name from ord o join cust c on c.id=o.cust_id where o.id=7;
select o.id,c.name from ord o left join cust c on c.id=o.cust_id where o.id in (7,11,3200,3299,22) order by 1;
select o.id,c.name from cust c right join ord o on c.id=o.cust_id where o.id in (7,11,3200,3299,22) order by 1;
select o.id,c.name from ord o right join cust c on c.id=o.cust_id where c.id in (7,14,2999,3000) order by 1,2;
select o.id,c.name from ord o full join cust c on c.id=o.cust_id where c.id in (7,14,2999,3000) order by 1,2;
select count(*),count(o.id),count(c.id) from (select * from ord where id<30) o full join cust c on c.id=o.cust_id;
select o.id,c.id from ord o join cust c on c.code=o.code where o.id between 100 and 110 order by 1;
select o.id,e.what from ord o join ev e on e.at=o.at where o.id between 100 and 112 order by 1;
select o.id,e.what from ord o left join ev e on e.at=o.at where o.id between 100 and 112 order by 1;
select o.id,i.line,i.sku,s.price from ord o join item i on i.ord_id=o.id join sku s on s.sku=i.sku where o.cust_id=77 order by 1,2;
select o.id,i.line,i.sku,s.price from ord o left join item i on i.ord_id=o.id left join sku s on s.sku=i.sku where o.cust_id=77 order by 1,2;
select o.id,i.line,s.price from ord o left join (item i join sku s on s.sku=i.sku) on i.ord_id=o.id where o.cust_id in (77,84) order by 1,2;
select o.id,i.line,s.price,c.name from cust c left join ord o on o.cust_id=c.id left join item i on i.ord_id=o.id and i.line>0 left join sku s on s.sku=i.sku and s.price>100 where c.id in (77,78,2999) order by 4,1,2;
select c.name,o.id from cust c, ord o where c.id=o.cust_id and c.id=77 order by 2;
select c.name,o.id,i.line from cust c, ord o, item i where c.id=o.cust_id and i.ord_id=o.id and c.name='c77' order by 2,3;
select c.name,o.id,i.line from cust c, ord o, item i where c.id=o.cust_id and i.ord_id=o.id and c.code='k77' order by 2,3;
select * from item a join item b using(ord_id,line) where a.ord_id=50 order by line;
select a.ord_id,a.line from item a join item b using(ord_id,line) where a.sku='s51' order by 1,2;
select a.id,b.id from ord a join ord b on a.cust_id=b.cust_id and a.id<b.id where a.id=8 order by 2;
select s.id,o.id from small s join ord o on o.cust_id=s.c order by 1,2;
select s.id,count(o.id) from small s left join ord o on o.cust_id=s.c group by 1 order by 1;
select s.id,o.id from small s join ord o on o.cust_id=s.c where s.id=999;
select s.id,o.id from small s left join ord o on o.cust_id=s.c where s.id=999;
select count(*) from ord o join small s on o.cust_id=s.c where s.id>100;
select s.id,c.id from small s left join ord o on o.id=s.c left join cust c on c.id=o.cust_id order by 1,2;
select s.id,c.id from small s full join ord o on o.id=s.c left join cust c on c.id=o.cust_id where s.id<9 order by 1,2;
select s.id,c.id from small s full join (select * from cust where id<5) c on c.id=s.id order by 1,2;
select o.id from ord o join ord p on p.u=o.u where p.id=9;
select o.id,p.id from ord o join ord p on p.d=o.d where p.id=9 order by 1;
select c.id,x.n from cust c join lateral (select count(*) n from ord o where o.cust_id=c.id) x on true where c.id in (7,8,9) order by 1;
select c.id,(select count(*) from ord o join item i on i.ord_id=o.id where o.cust_id=c.id) n from cust c where c.id in (7,8,9,70) order by 1;
with t as (select * from ord where cust_id=77) select t.id,i.line from t join item i on i.ord_id=t.id order by 1,2;
select o.id,c.name from ord o join cust c on c.id=o.cust_id where o.at between '2026-01-01 00:10:00' and '2026-01-01 00:10:05' order by o.at desc limit 3;
select o.id from ord o join cust c on c.id=o.cust_id::bigint where o.id=7;
select o.id from ord o join cust c on c.id+1=o.cust_id where o.id=7;
select o.id from ord o join cust c on c.id=o.cust_id and c.region>40 where o.id<40 order by 1;
select o.id,c.id from ord o left join cust c on c.id=o.cust_id and c.region>40 where o.id<40 order by 1;
select o.id,c.id from ord o left join cust c on c.id=o.cust_id where o.id<40 and c.id is null order by 1;
select o.id,c.id from ord o join cust c on c.id=o.cust_id where o.id=7 for update;
select o.id,c.id from ord o join cust c on c.id=o.cust_id where o.id<40 order by o.id limit 3 for update of o;
update ord o set code='zz' from cust c where c.id=o.cust_id and c.id=77 returning o.id;
delete from item i using ord o where i.ord_id=o.id and o.cust_id=77 returning i.ord_id,i.line;
begin;
insert into ord values(9001,77,'2027-01-01','q');
select o.id,c.name from cust c join ord o on o.cust_id=c.id where c.id=77 order by 1;
delete from cust where id=77;
select o.id,c.name from ord o left join cust c on o.cust_id=c.id where o.cust_id=77 order by 1;
rollback;
begin isolation level serializable;
select o.id,c.name from cust c join ord o on o.cust_id=c.id where c.id=77 order by 1;
commit;
create view cov as select o.id,c.name,c.id cid from ord o join cust c on c.id=o.cust_id;
select * from cov where id=7;
select * from cov where cid=77 order by id;
create temp table tt as select id from ord where id<5;
select tt.id,o.cust_id from tt join ord o using(id) order by 1;
select o.id,c.name from ord o natural join (select id as cust_id,name from cust) c where o.id=7;
select o.id,count(*) from ord o join item i on i.ord_id=o.id where o.cust_id in (70,77) group by 1 having count(*)>1 order by 1;
select sum(i.qty) from item i join ord o on o.id=i.ord_id where o.cust_id=70;
select 1 from ord o join cust c on c.id=o.cust_id where o.id=11;
create table it(ord_id bigint, line int, sku text, primary key(ord_id,line));
insert into it select i%4000+1, i/4000, 's'||i%2500 from generate_series(1,12000) i;
select * from it where ord_id=50 order by line;
select * from it where ord_id in (50,51) order by 1,2;
select * from it where (ord_id=50 and line=0) or (ord_id=50 and line=1) order by 1,2;
select * from it where (ord_id=50 and line=0) or (ord_id=51 and line=1) order by 1,2;
select * from it where ord_id in (50,51) and line in (0,1) order by 1,2;
select * from it where ord_id=50 and line in (0,2) order by 1,2;
# Leave nothing for the next corpus's catalogue reads to find.
drop table tt
drop view cov
set search_path = public
set client_min_messages = warning
drop schema if exists jbk cascade
