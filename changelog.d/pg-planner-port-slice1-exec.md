### The PostgreSQL server reads a single-table SELECT's rows with the scan its EXPLAIN prints

Under the planner port's `auto` mode (the default), a single-table SELECT
the client sends reads its table with the scan the port plans
(`tasks/plan-pg-planner-port.md`, PR 5). That scan sets the order its rows
come back in: a sequential or bitmap heap scan's is the heap's, and a
B-tree index scan's is the index's. The scan is the one EXPLAIN prints, so
EXPLAIN and the rows cannot be two answers (RP-1120).

#### Changed

- The executor's scan of a routed SELECT is the port plan's. It plans from
  the statement alone, so it does not see an IN list's NULLs or a LIKE's
  pattern. Where those facts would make EXPLAIN's plan read the table
  another way, EXPLAIN stays with the old planner, as the executor does. A
  backward index scan, or an index other than a B-tree, is still read as
  the old planner chooses. SERIALIZABLE's lock granularity still follows
  the old planner.
