-- The indexes and constraints of a partitioned table and its partitions.
create table p (id int, a int, b text) partition by range (id);
create table p1 partition of p for values from (0) to (10);
create table p2 partition of p for values from (10) to (20);
create index p_a on p (a);
create unique index on p (id);
create index p1_only on p1 (b);
select schemaname, tablename, indexname, indexdef from pg_indexes where schemaname='public' order by 1,2,3;
--: schemaname name, tablename name, indexname name, indexdef text
--| public | p | p_a | CREATE INDEX p_a ON ONLY public.p USING btree (a)
--| public | p | p_id_idx | CREATE UNIQUE INDEX p_id_idx ON ONLY public.p USING btree (id)
--| public | p1 | p1_a_idx | CREATE INDEX p1_a_idx ON public.p1 USING btree (a)
--| public | p1 | p1_id_idx | CREATE UNIQUE INDEX p1_id_idx ON public.p1 USING btree (id)
--| public | p1 | p1_only | CREATE INDEX p1_only ON public.p1 USING btree (b)
--| public | p2 | p2_a_idx | CREATE INDEX p2_a_idx ON public.p2 USING btree (a)
--| public | p2 | p2_id_idx | CREATE UNIQUE INDEX p2_id_idx ON public.p2 USING btree (id)
select c.relname, c.relkind, i.indisunique, pg_get_indexdef(c.oid) from pg_class c join pg_index i on i.indexrelid = c.oid join pg_namespace n on n.oid = c.relnamespace where n.nspname = 'public' order by 1;
--: relname name, relkind char, indisunique bool, pg_get_indexdef text
--| p1_a_idx | i | f | CREATE INDEX p1_a_idx ON public.p1 USING btree (a)
--| p1_id_idx | i | t | CREATE UNIQUE INDEX p1_id_idx ON public.p1 USING btree (id)
--| p1_only | i | f | CREATE INDEX p1_only ON public.p1 USING btree (b)
--| p2_a_idx | i | f | CREATE INDEX p2_a_idx ON public.p2 USING btree (a)
--| p2_id_idx | i | t | CREATE UNIQUE INDEX p2_id_idx ON public.p2 USING btree (id)
--| p_a | I | f | CREATE INDEX p_a ON ONLY public.p USING btree (a)
--| p_id_idx | I | t | CREATE UNIQUE INDEX p_id_idx ON ONLY public.p USING btree (id)
alter table p add primary key (id);
select schemaname, tablename, indexname, indexdef from pg_indexes where schemaname='public' order by 1,2,3;
--: schemaname name, tablename name, indexname name, indexdef text
--| public | p | p_a | CREATE INDEX p_a ON ONLY public.p USING btree (a)
--| public | p | p_id_idx | CREATE UNIQUE INDEX p_id_idx ON ONLY public.p USING btree (id)
--| public | p | p_pkey | CREATE UNIQUE INDEX p_pkey ON ONLY public.p USING btree (id)
--| public | p1 | p1_a_idx | CREATE INDEX p1_a_idx ON public.p1 USING btree (a)
--| public | p1 | p1_id_idx | CREATE UNIQUE INDEX p1_id_idx ON public.p1 USING btree (id)
--| public | p1 | p1_only | CREATE INDEX p1_only ON public.p1 USING btree (b)
--| public | p1 | p1_pkey | CREATE UNIQUE INDEX p1_pkey ON public.p1 USING btree (id)
--| public | p2 | p2_a_idx | CREATE INDEX p2_a_idx ON public.p2 USING btree (a)
--| public | p2 | p2_id_idx | CREATE UNIQUE INDEX p2_id_idx ON public.p2 USING btree (id)
--| public | p2 | p2_pkey | CREATE UNIQUE INDEX p2_pkey ON public.p2 USING btree (id)
create table p3 partition of p for values from (20) to (30);
select schemaname, tablename, indexname, indexdef from pg_indexes where schemaname='public' order by 1,2,3;
--: schemaname name, tablename name, indexname name, indexdef text
--| public | p | p_a | CREATE INDEX p_a ON ONLY public.p USING btree (a)
--| public | p | p_id_idx | CREATE UNIQUE INDEX p_id_idx ON ONLY public.p USING btree (id)
--| public | p | p_pkey | CREATE UNIQUE INDEX p_pkey ON ONLY public.p USING btree (id)
--| public | p1 | p1_a_idx | CREATE INDEX p1_a_idx ON public.p1 USING btree (a)
--| public | p1 | p1_id_idx | CREATE UNIQUE INDEX p1_id_idx ON public.p1 USING btree (id)
--| public | p1 | p1_only | CREATE INDEX p1_only ON public.p1 USING btree (b)
--| public | p1 | p1_pkey | CREATE UNIQUE INDEX p1_pkey ON public.p1 USING btree (id)
--| public | p2 | p2_a_idx | CREATE INDEX p2_a_idx ON public.p2 USING btree (a)
--| public | p2 | p2_id_idx | CREATE UNIQUE INDEX p2_id_idx ON public.p2 USING btree (id)
--| public | p2 | p2_pkey | CREATE UNIQUE INDEX p2_pkey ON public.p2 USING btree (id)
--| public | p3 | p3_a_idx | CREATE INDEX p3_a_idx ON public.p3 USING btree (a)
--| public | p3 | p3_id_idx | CREATE UNIQUE INDEX p3_id_idx ON public.p3 USING btree (id)
--| public | p3 | p3_pkey | CREATE UNIQUE INDEX p3_pkey ON public.p3 USING btree (id)
drop index p_a;
select schemaname, tablename, indexname, indexdef from pg_indexes where schemaname='public' order by 1,2,3;
--: schemaname name, tablename name, indexname name, indexdef text
--| public | p | p_id_idx | CREATE UNIQUE INDEX p_id_idx ON ONLY public.p USING btree (id)
--| public | p | p_pkey | CREATE UNIQUE INDEX p_pkey ON ONLY public.p USING btree (id)
--| public | p1 | p1_id_idx | CREATE UNIQUE INDEX p1_id_idx ON public.p1 USING btree (id)
--| public | p1 | p1_only | CREATE INDEX p1_only ON public.p1 USING btree (b)
--| public | p1 | p1_pkey | CREATE UNIQUE INDEX p1_pkey ON public.p1 USING btree (id)
--| public | p2 | p2_id_idx | CREATE UNIQUE INDEX p2_id_idx ON public.p2 USING btree (id)
--| public | p2 | p2_pkey | CREATE UNIQUE INDEX p2_pkey ON public.p2 USING btree (id)
--| public | p3 | p3_id_idx | CREATE UNIQUE INDEX p3_id_idx ON public.p3 USING btree (id)
--| public | p3 | p3_pkey | CREATE UNIQUE INDEX p3_pkey ON public.p3 USING btree (id)
