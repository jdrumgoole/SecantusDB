### EXPLAIN prints `length` over a tsvector, bytea or bit without a cast to text

The Rust PostgreSQL server's deparse took every `length` call for the text
overload, so `length(c::tsvector)` printed as `length(((c)::tsvector)::text)`.

#### Fixed

- `length` keeps its tsvector, bytea and bit overloads, and `octet_length`
  its bytea and bit ones, when EXPLAIN prints the call, as PostgreSQL 15 does.
  Fixes RP-1782 (tests/backlog/test_rp_explain_costs.py::test_plan[a call over a tsvector prints no cast to text])
