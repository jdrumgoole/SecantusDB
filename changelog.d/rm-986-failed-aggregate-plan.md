### A failed `aggregate`'s profile entry names its plan

An `aggregate` that parses, plans and then fails as it runs (a `$mergeObjects`
of a number, an `$add` of a string) now names its `planSummary` and
`queryFramework` in its profile entry and slow-query line, as mongod 8.2.11's
does. One refused while it parses still names neither.

#### Fixed

- Fixes RM-986 (tests/backlog/test_rm_found_2026_12_01_rm938.py::test_a_failed_aggregates_entry_names_its_plan)
