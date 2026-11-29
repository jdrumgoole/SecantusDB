### Rust PG server: renaming a domain outside `public` renames it

`ALTER DOMAIN s.d RENAME TO e` answered `ALTER DOMAIN` and left the domain
named `d`, so `s.e` did not exist and `s.d` still did. A domain records its
whole catalog key (`s.d`) as its name, and the rename rewrote only fields
holding the bare name; it now moves a qualified name to the new key, as
`SET SCHEMA` already did. The domain keeps its checks and the columns that
use it, as on PostgreSQL 15.20.

#### Fixed

- Fixes RP-1218 (tests/backlog/test_rp_found_rp1085.py::test_rename_non_public_domain,
  tests/backlog/test_rp_found_rp1085.py::test_renamed_non_public_domain_follows_its_column)
