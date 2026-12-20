### DROP SCHEMA ... CASCADE quotes the names of what it drops

The Rust PostgreSQL server's DROP SCHEMA named the types and relations it
cascaded to unquoted (`type s.Qy`, `table s.T`); it now quotes each part as
PostgreSQL's `getObjectDescription` does (`type s."Qy"`, `table s."T"`), in
the notice, in the refusal's DETAIL lines and in the schema it names.

#### Fixed

- Fixes RP-1945 (tests/backlog/test_rp_found_rp1222.py::test_drop_cascade_detail_quotes_names)
