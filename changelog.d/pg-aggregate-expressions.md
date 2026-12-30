### PostgreSQL: arithmetic on a sum of a `bigint` lost its fraction

`sum()` of a `bigint` column is a `numeric` in PostgreSQL. The server said so to
the client but kept an integer, so anything computed from the sum was computed
in integers.

#### Fixed

- `sum(b) / 2` over a `bigint` answered 3 where PostgreSQL answers 3.5, without
  an error: directly, in a subquery, a CTE, a view, a window, a `HAVING` or a
  PL/pgSQL function. Released versions up to 0.1.0-beta.22 have this.
- `sum()` of a `time` answered 0 and `avg()` of one NULL. They are intervals.
- `max(ts) - min(ts)`, `now() - max(d)`, `-max(t)`, `max(i) - min(i)` over
  `inet` and arithmetic on an `avg()` of an interval were refused.
- `greatest(max(e), min(e))` and `row(max(e), 1)` over an enum picked by the
  labels' spelling, not their order.
- `concat()`, `concat_ws()` and `format()` of an array printed the server's own
  notation for it, not `{1,2}`.
- `HAVING sum(x) > '10'` compared text, and returned no rows.
- An aggregate of an enum or a range that PostgreSQL does not have (`sum(e)`,
  `max(r)`) answered instead of being refused.
- pg_trgm's `a % b` and `a <-> b` between two columns were refused.
