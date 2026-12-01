### Rust PG server: a rule action's missing relation or column is refused

PostgreSQL analyses a rule's actions before it defines the rule, so a name
that names nothing refuses the `CREATE RULE`. The Rust PG server's analysis
took a name it could not find as one it might not know of, and stored a rule
that could not run. Its catalog now holds every relation a statement can
name, the session's temporary ones included, and a relation whose columns
are not all known there is never reported as missing one. So a missing name
raises PostgreSQL's own error, with its position, DETAIL and HINT.

#### Fixed

- `create rule ... do instead insert into nosuch values (1)` is 42P01 at the
  name, and a missing column in an action or a rule's WHERE is 42703, with
  the HINT naming the closest column. So are a missing FROM entry, an
  ambiguous or repeated column, a forward reference to a WITH item and a
  missing `regclass` literal, in a rule, a view or a materialized view.
- `create rule ... as on select ... do instead select nosuchcol` is the
  missing column's 42703, not the 42P17 `_RETURN` name check.
- A view or rule that reads or writes a temporary table has its trees in
  `pg_rewrite`.
- A catalog's name taken by a user's own relation on the search path no
  longer changes what the analysis reads.
- A materialized view over a temporary table is 0A000.
- A rule action on an index or a composite type, or on a column a sequence
  does not have, is 42809.
- The 42804 of a rule action's assignment is positioned at its expression.
- A forward reference to a WITH item has its DETAIL as well as its HINT.
- A recursive query in an aborted block is 25P02, never its own error.

Fixes RP-1361 (tests/backlog/test_rp_found_rp1217.py::test_rule_action_missing_name_refused,
tests/backlog/test_rp_found_rp1361.py::test_missing_relation_refused)
Fixes RP-1639 (tests/backlog/test_rp_found_rp1361.py::test_materialized_view_over_temp_table_refused)
Fixes RP-1640 (tests/backlog/test_rp_found_rp1361.py::test_relation_of_the_wrong_kind_refused)
Fixes RP-1641 (tests/backlog/test_rp_found_rp1361.py::test_assignment_type_error_positioned)
Fixes RP-1642 (tests/backlog/test_rp_found_rp1361.py::test_forward_with_reference_has_its_detail)
Fixes RP-1643 (tests/backlog/test_rp_found_rp1361.py::test_recursive_query_in_an_aborted_block)
