### Rust MongoDB server: an exclusion in front of a `$lookup` runs and is explained as mongod's

An exclusion (`{$project: {b: 0}}` or `$unset`) is taken into the query only
when the stages after it read the whole document, as on mongod 8.2.11. A
`$lookup` on join fields behind one then runs in the slot-based engine and
is explained with mongod's plan and `executionStats`.

#### Fixed

- When later stages read only some fields (a `$group`, `$count`, an
  inclusion `$project` ...), the query projects those fields and the
  exclusion stays in the pipeline. Every exclusion used to be taken.
- The fields later stages read are worked out through a `$lookup` on join
  fields, `$bucket`, `$bucketAuto`, `$sortByCount`, `$facet`, `$unionWith`
  and an exclusion, which hides no field read after it.
- An exclusion, `$unset`, `$facet`, `$redact` or `$unionWith` after the
  `$lookup` keeps its slot-based plan in `explain`.
- An `$unset` of a path, and an exclusion written as a nested document, are
  listed as mongod lists them.
- A `$bucketAuto` is listed with its default `output` and its constants as
  `$const`.

Fixes part of RM-827 (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_after_an_exclusion_is_explained_as_sbe,
tests/backlog/test_rm_lookup_sbe.py::test_an_exclusion_stays_when_later_stages_read_some_fields).
Fixes RM-942 (tests/backlog/test_rm_exclusion_listing.py::test_a_bucket_auto_is_listed_with_its_output).
RM-941 is filed: two exclusions in a row are not merged.
