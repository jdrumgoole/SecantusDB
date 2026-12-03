### CREATE CAST refuses a pseudo-type by name

The Rust PostgreSQL server now refuses a `CREATE CAST` whose source or
target is a pseudo-type (`record`, `void`, `anyelement`, `"any"`,
`unknown`, `cstring` and the rest) with PostgreSQL's 42809 `source data
type record is a pseudo-type` (or `target`), where it used to say the type
did not exist. As in PostgreSQL's `CreateCast`, both types are looked up
first, then the source and the target are checked, before the
same-type check and the function lookup, and the message names the type
as it was written (`pg_catalog.record`, `record[]`).

#### Fixed

- `secantus-pg` (`casts.rs`) / `secantus-pgplan` (`user_casts.rs`): a
  pseudo-type in `CREATE CAST` is 42809, not 42704.
  Fixes RP-1175 (tests/backlog/test_rp_found_rp1086.py::test_create_cast_pseudo_type)
