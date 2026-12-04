### EXPLAIN keeps a LEFT JOIN that a removed join's ON tied to another table

PostgreSQL removes a LEFT JOIN that nothing reads when its inner table is
unique on its ON's columns. Removing one join can leave another removable:
the first join's ON may have been the only thing that read the second's inner
table. That holds only when the first ON needed the column at relations inside
the second join. A column the ON also tied to a third table is still needed
there, and the second join stays. The Rust PostgreSQL server removed it anyway.
For `select y.c from s30 y left join p20 x on x.a = y.a join s30 w on w.a = y.b
left join p20 z on z.a = w.b and z.b = x.b` it joined `y` to `w` alone, where
PostgreSQL 15.20 keeps the left join to `x`.

#### Fixed

- `secantus-pgplan`: each removed join records the relations its ON still
  needs those columns at. That is its `ojscope` (`make_outerjoininfo`'s
  minimum sides, with the strictness rule for a lower outer join), less the
  removed relation. A later join is removable only when they lie inside its own
  minimum sides, as `join_is_removable` checks `attr_needed`. Fixes RP-1540
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a left join a removed join's on ties to a third table is kept]`,
  and `join_removal::rp1060_join_removal::a_removed_joins_on_keeps_a_join_it_ties_to_a_third_table`,
  whose five shapes were measured on PostgreSQL 15.20).
