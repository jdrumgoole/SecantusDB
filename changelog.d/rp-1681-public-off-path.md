### Rust PG server: `to_regclass`, regclass arguments and a self-REFERENCES no longer reach `public` off the path

With `public` left off `search_path`, a bare name no longer finds a `public` table through `to_regclass`, a regclass function argument such as `pg_relation_size('t')`, or a table's REFERENCES to itself in `create table public.t (...)`. These now give PostgreSQL's NULL or 42P01.

#### Fixed

- Fixes RP-1681 (tests/backlog/test_rp_found_rp1369.py::test_name_still_reaching_public_off_path)
