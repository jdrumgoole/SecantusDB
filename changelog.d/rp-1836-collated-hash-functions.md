### The hash functions hash under a nondeterministic collation

`hashtext`, `hashtextextended`, `hashbpchar` and `hashbpcharextended` now
take the call's input collation, as PostgreSQL's do (`PG_GET_COLLATION`):
under a nondeterministic ICU collation they hash ICU's sort key, so
`hashtext('A' collate ci) = hashtext('a' collate ci)`.

#### Fixed

- The hash functions hashed a string's bytes whatever its collation, so two
  values a nondeterministic collation calls equal hashed apart.

Fixes RP-1836 (tests/backlog/test_rp_found_rp1436.py::test_the_hash_functions_hash_under_a_nondeterministic_collation)
