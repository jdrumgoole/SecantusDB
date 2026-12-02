### The Rust MongoDB server reads a tailable find with a collection scan

mongod reads a tailable `find` of a capped collection in insertion order,
with a collection scan, whatever the query. The Rust MongoDB server planned
it as any other find, so a range on an indexed field returned its documents
in index order, and hints, `min` and `max` were applied or refused.

#### Fixed

- A tailable `find` of a capped collection, its explain and its profiler
  `planSummary` are a COLLSCAN. A hint, `min` and `max` are ignored, except
  that a `$natural` hint sets the direction. Under `notablescan` the scan is
  refused (291) in mongod's words for a tailable query. Fixes RM-950
  (tests/backlog/test_rm_found_rm823.py::test_a_tailable_read_of_a_capped_collection_scans_it).
- A `find` whose `min` and `max` name different fields is refused with 51176
  when it is parsed, and so is its explain. Fixes RM-1010
  (tests/backlog/test_rm_found_rm950.py::test_min_and_max_name_the_same_fields).
- The explain of a tailable scan reports `isEOF: 0`, as do the stages above
  it, except a LIMIT that returned all its documents. Fixes RM-1011
  (tests/backlog/test_rm_found_rm950.py::test_a_tailable_scan_is_never_at_its_end).
- Explaining a `find` refuses a `$natural` hint other than 1 or -1. Fixes
  RM-1012
  (tests/backlog/test_rm_found_rm950.py::test_explain_refuses_a_bad_natural_hint).
