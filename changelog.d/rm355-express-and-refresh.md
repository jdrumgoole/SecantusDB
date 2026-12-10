### An equality find with `limit: 1` is answered by the express executor from any plain index, and a restarted session reads its history twice

mongod 8.2.11 plans an equality `find` with `limit: 1` as `EXPRESS_IXSCAN`
over any plain index keyed first by the field (`getIndexForExpressEquality`:
the one with the fewest keys), not only a unique index on that field alone;
`explain` and the `Slow query` line now say so. An index of another collation
is no candidate for an equality or range over an object or array value, as for
a string. The session history read (RM-355) now also makes mongod's second
`find` of `config.transactions` over a store that holds the session's row.

#### Fixed

- The express plan for a non-unique or compound index under `limit: 1`
  (`tests/backlog/test_rm_express_user_index.py`), the collated index and an
  object or array value, and the row-exists history read; in part RM-355
  (`tests/backlog/test_rm_355_364.py::test_a_session_with_a_row_reads_its_history_twice`).
