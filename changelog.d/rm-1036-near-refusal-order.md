### Rust MongoDB server: a malformed near query is refused in mongod's order

A `$match` holding `$near` is now refused with 5626500 before its operand is
read, as mongod 8.2 does, and a `$maxDistance` / `$minDistance` ahead of the
near operator is an unknown operator (2) rather than "near must be first".

#### Fixed

- Fixes RM-1036 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_malformed_near_is_refused_in_mongods_order)
- A `$near` in a `$match` of a `$facet`, `$lookup` or `$unionWith`
  pipeline, and a malformed one in a `$geoNear` query, are refused with
  5626500 as on mongod (part of RM-1053:
  tests/backlog/test_rm_found_2026_12_01_rm911.py::test_a_near_in_a_sub_pipeline_is_refused,
  tests/backlog/test_rm_found_2026_12_01_rm911.py::test_a_near_in_a_geo_nears_query_is_refused;
  the view-explain case stays open).
