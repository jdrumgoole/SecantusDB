### MERGE reads a `schema.table.column` reference to its target

A MERGE whose ON clause or actions name the target by three names, such
as `public.w.id`, now resolves it as PostgreSQL does, rather than failing
with 42P01. A WHEN NOT MATCHED action still cannot see the target, and
gives PostgreSQL's 42P01 `invalid reference to FROM-clause entry`.

#### Fixed

- Fixes RP-1664 (tests/backlog/test_rp_found_rp1363.py::test_merge_three_part_reference)
