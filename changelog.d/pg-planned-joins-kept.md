### PostgreSQL server: a join planned with its subqueries was kept for good

Every statement with a join left its plan in the memory of the thread that
planned it, unless a simpler statement was planned there next. A tool that
reads the catalogs, as SQLAlchemy's and Alembic's reflection does, cost about
1 MB a query, until the server was restarted.

#### Fixed

- Planning forgets the joins of its own statement when it ends, and keeps those
  of a statement it runs inside
  (`joins::tests::a_statement_leaves_no_planned_join_behind`).
