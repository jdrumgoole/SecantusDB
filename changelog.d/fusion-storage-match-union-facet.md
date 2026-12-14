### A fusion's closing stages count the storage mongod keeps, and a `$match` behind one moves into it

A `$rankFusion` or `$scoreFusion` reports in `explain` the memory and the
stages mongod 8.2.11 does when a `$sort` or `$match` follows it, when it sits
in a `$unionWith`, and (in part) when it sits in a `$facet`.

#### Fixed

- A `$sort` behind a `$rankFusion` counted the fusion's closing
  `$replaceRoot` as read BSON. The new root is the sub-document the
  `$group`'s `$first` held, which is that document's own storage: the
  metadata it carries and the cache a read of `docs._id` filled, both of
  which `MutableDocument` clones when the root takes the input's metadata.
  `docstore::Stored` keeps that cache in the shared value and counts it once
  a stage writes to the document or takes it as a root. Fixes RM-10008
  (tests/backlog/test_rm_found_2026_12_14_rm830.py::test_a_sort_behind_a_rank_fusion_counts_the_storage_the_fusion_left).
- A `$match` behind a `$rankFusion` or `$scoreFusion` stayed last. `explain`
  now hands the optimizer the stages the fusion's end runs as, so a `$match`
  moves through them as it does through any pipeline (a `$replaceRoot` of
  `$docs`, the `$sort`, the `$setMetadata`, the exclusion `$project`, a
  user's `$sort`), and each of those stages lists with its own `nReturned`.
  Fixes RM-10009
  (tests/backlog/test_rm_found_2026_12_14_rm830.py::test_a_match_behind_a_rank_fusion_moves_in_front_of_its_closing_stages,
  ::test_a_match_behind_a_score_fusion_moves_in_front_of_its_closing_stages).
  An `explain` of `[<$rankFusion>, {$sort}, {$match}]` no longer fails with
  an internal error.
- `explain` listed a fusion inside a user's `$unionWith` as the stages it
  was written with. It explains that pipeline as an aggregate of its own,
  as mongod does. Fixes RM-10010
  (tests/backlog/test_rm_found_2026_12_14_rm830.py::test_a_union_with_a_rank_fusion_lists_the_stages_it_desugars_into).
- A `$rankFusion` inside a `$facet` runs as the stages mongod desugars it
  into, and `explain` counts them: the facet's sorts, group and output now agree
  with mongod's. RM-10012 stays open for the rest.
- A constant (`{$const: x}`) already in an expression is listed as it is, not
  wrapped again.
