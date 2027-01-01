### A cancelled long statement answers at once on the PostgreSQL server

After a cancel, a statement timeout or `pg_terminate_backend`, `secantusd-pg`
read the whole statement again to look for the place the error points at.
PostgreSQL gives these errors no position. On a statement with 200,000 values
in an `IN` list that held the answer back by about 0.04 s, and by 0.2 s on a
busy machine.

#### Fixed

- A cancelled or timed-out statement is answered without another pass over its
  text.
