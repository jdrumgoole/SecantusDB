### Rust PG server: a call is rewritten wherever it is written

A built-in called with named arguments (`make_interval(secs => 5)`), an
operator's function (`int4pl(1, 2)`) or a cast in call form
(`date('2020-01-02')`) now answers in `DISTINCT ON`, `VALUES`,
`xmlelement`, an aggregate's `FILTER` and `ORDER BY`, and a window's
`PARTITION BY` and `ORDER BY`, as PostgreSQL 15 does.

#### Fixed

- These calls were 42883 or 0A000 in those places: the rewrite that
  resolves them did not walk into them.

Fixes RP-1505 (tests/backlog/test_rp_287_found.py::test_a_call_is_rewritten_wherever_it_is_written)
