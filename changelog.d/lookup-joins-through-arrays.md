### A `$lookup` goes through arrays on both of its join fields

A `localField` or `foreignField` through an array of objects joined the
wrong documents. A `$lookup` now reads the values at `localField` as
`mongod` 8.2.11 does and matches them as the query `mongod` builds, with or
without an index and with or without a `pipeline`.

#### Fixed

- A `localField` through an array of objects, an earlier `$lookup`'s `as`
  included, joins on each element's value; it joined as null. An array
  position in the path is read as `mongod` reads it (`00` is a field name).
  Fixes RM-904 (`tests/backlog/test_rm_lookup_local_array.py::test_a_local_field_through_an_array_of_objects_joins`,
  `tests/backlog/test_rm_lookup_local_array.py::test_the_values_a_local_path_joins_on`).
- With no index on it, or with a `pipeline`, a `foreignField` through an
  array joined nothing to its values and wrongly joined null; an array in
  an array did not join its equal.
  Fixes RM-1050 (`tests/backlog/test_rm_lookup_local_array.py::test_a_foreign_field_goes_through_arrays`).
- Over an index, a local regex joined the strings it matches, and a local
  document with a `$` key failed the aggregate. Each joins its equal.
  Fixes RM-1051 (`tests/backlog/test_rm_lookup_local_array.py::test_a_regex_or_a_dollar_document_joins_its_equal`).
- Over an index, a join ignored the aggregate's collation.
  Fixes RM-1052 (`tests/backlog/test_rm_lookup_local_array.py::test_an_indexed_join_follows_the_collation`).
