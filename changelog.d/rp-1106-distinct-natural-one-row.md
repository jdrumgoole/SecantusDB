### EXPLAIN removes a LEFT JOIN to a distinct subquery, a NATURAL one, and a one-row one whose columns are read

PostgreSQL drops a LEFT JOIN nothing reads when its inner side gives each
outer row at most one match. The Rust PostgreSQL server's EXPLAIN knew that
of a uniquely indexed table only. It now also takes a subquery's own proof
(DISTINCT, DISTINCT ON, GROUP BY, an aggregate with no GROUP BY, UNION and
the like), judges a NATURAL join as the USING join it is, and replaces the
columns of a one-row subquery joined ON TRUE by their expressions when only
the select list reads them.

A server crash found on the way is fixed too: a CTE named as the table it
reads (`WITH k AS (SELECT * FROM k) SELECT a FROM k`) overflowed the stack
and aborted the whole server, with or without EXPLAIN.

#### Fixed

- `WITH k AS (SELECT * FROM k) ...` aborted the server: a CTE's query was
  typed with the CTE itself in view. It sees only the CTEs before it, as in
  PostgreSQL. Fixes RP-1684 (tests/backlog/test_rp_found_rp1106.py::test_a_cte_named_as_the_table_it_reads)
- `secantus-pgplan` (`distinct_query.rs`): `query_is_distinct_for`. Only an
  equality to the outer side counts, as PostgreSQL takes none of a
  subquery's restrictions. The written statement is still planned, so an
  error inside the subquery is still raised. With a nondeterministic
  collation in the database, text columns are not compared.
- `secantus-pgplan` (`from_columns.rs`): a NATURAL join becomes its USING
  join, and a `*` the columns it lists (merged ones first), so `select *`
  over a join whose inner columns are all merged no longer keeps it.
- A one-row subquery's ON that folds to TRUE (`true`, or `s.a = 1` over
  `select 1 as a`) makes it an inner join, its columns output at the scan.
  A one-row `VALUES` list and a `WHERE true` count as one row.
- An integer equated to a unique `numeric`, or an integer or `numeric` to a
  unique float column, now fixes that column: PostgreSQL casts the outer
  side. A join to one row is kept once another join has been removed, as
  `remove_useless_result_rtes` runs first.
- Fixes RP-1106 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a distinct subquery nothing reads is removed], tests/backlog/test_rp_explain_costs.py::test_plan[a natural left join nothing reads is removed], tests/backlog/test_rp_explain_costs.py::test_plan[a left join on true to a one-row subquery the query reads is removed])
- EXPLAIN planned `select s.a, count(*) from e cross join (select 1 as a) s
  group by e.b`, which PostgreSQL refuses (42803). Fixes RP-1685 (tests/backlog/test_rp_found_rp1106.py::test_explain_refuses_an_ungrouped_one_row_column)
- The 42803 for an ungrouped column of a join named an internal source
  (`column ".join.0.k.b"`), not `k.b`. Fixes RP-1686 (tests/backlog/test_rp_found_rp1106.py::test_an_ungrouped_column_of_a_join_is_named_by_its_relation)

Filed: RP-1687 (a join's ON is not analysed), RP-1688 (a one-row
subquery's column read outside the select list), RP-1689 (a distinct
LATERAL or set-returning subquery) and RP-1690 (EXPLAIN does not inline a
CTE named as its table).
