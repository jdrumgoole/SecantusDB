### An INSERT ... SELECT of fewer columns works through a conditional rule

The Rust PostgreSQL server's rule rewrite sized an `INSERT INTO t SELECT`
by the table's width, so a SELECT giving fewer columns than `t` has was
42601 when `t` carried a conditional rule. It now counts the SELECT's own
columns, and the rest take their defaults, as in PostgreSQL.

#### Fixed

- Fixes RP-1722 (tests/backlog/test_rp_found_rp1418.py::test_an_insert_select_of_fewer_columns_through_a_rule)
