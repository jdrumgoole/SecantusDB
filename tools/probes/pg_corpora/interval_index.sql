# A UNIQUE index over an interval column is the column's own index, though the
# server keys it by the interval's sort key.
SET search_path = ivx, public
explain (costs off) select n from t order by i limit 3
explain (costs off) select n from t order by i desc limit 3
select n from t order by i limit 3
select n from t where i = '1 day'
select n from t where i = interval '24 hours'
insert into t values ('1 day', 0)
select indkey::text, indexprs is null from pg_index where indrelid = 'ivx.t'::regclass
SET search_path = public
# Leave nothing for the next corpus's catalogue reads to find.
set search_path = public
set client_min_messages = warning
drop schema if exists ivx cascade
