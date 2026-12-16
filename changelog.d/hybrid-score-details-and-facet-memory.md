### `explain` of a `$scoreFusion` with details and of a `$rankFusion` in a `$facet` counts as mongod does

`explain`'s memory figures and listing for two hybrid-search shapes now agree
with mongod 8.2.11.

#### Fixed

- A `$scoreFusion` with `scoreDetails: true` sorted 108 bytes a document less
  than mongod (146 with a custom `combination.expression`): the `combination`
  object of the details is an object of constants mongod folds into a
  `$const` over a document built field by field, which this server sized as
  a value over its BSON.
- A `$rankFusion` inside a `$facet` counted its first window 40 bytes high
  (the rank held the sort key as an array behind the `$replaceRoot`; the key
  a window's `$sort` attaches is now carried with the document's metadata),
  listed no stages for the `$unionWith` of its second input, and planned the
  query's `COLLSCAN` where mongod computes the sort key over it
  (`SORT_KEY_GENERATOR`).
- Fixes RM-10011 (`tests/backlog/test_rm_found_2026_12_14_rm830.py::test_a_score_fusion_with_details_counts_the_sort_it_closes_with`)
  and RM-10012 (`tests/backlog/test_rm_found_2026_12_14_rm830.py::test_a_rank_fusion_inside_a_facet_reports_the_memory_of_its_desugared_stages`).
