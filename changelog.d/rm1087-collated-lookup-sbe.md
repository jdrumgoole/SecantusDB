### A `$lookup` under a collation is explained as SBE behind index seeks, projections, dotted sorts and document or array comparisons

mongod 8.2.11 explains these `$lookup` pipelines with a slot-based plan; this server left them a classic `$cursor` and `$lookup`. The plan builder now takes the collator's slot where mongod does, prints document and array constants as `ValuePrinter` does, and prints a collated index's bounds as `CollationKey(0x...)`, in `find` explain too.

#### Fixed

- A `$lookup` behind a `$match` that compares to a document or an array, behind a `$project`, a dotted `$sort`, and behind a plain-index or collated-index seek (one point, several, a range, with a skip, a limit or a projection) is explained as SBE, as mongod does. Fixes RM-1087 (`tests/backlog/test_rm_1087_collated_lookup.py::test_a_lookup_behind_a_document_or_array_comparison_is_explained_as_sbe`, `::test_a_lookup_behind_a_project_under_a_collation_is_explained_as_sbe`, `::test_a_lookup_behind_a_dotted_sort_under_a_collation_is_explained_as_sbe`, `::test_a_lookup_behind_an_index_seek_under_a_collation_is_explained_as_sbe`, `::test_a_collated_index_scan_prints_its_string_bounds_as_collation_keys`).
- Index bounds under a collation order their intervals by the collation key.

#### Open

- RM-10070 to RM-10073: a collated `$in` list's order and duplicates, the empty-string bounds of a collated index, `$expr` / merged `$or` / quoted-string fronts, and an index seek with a sort on another key.
