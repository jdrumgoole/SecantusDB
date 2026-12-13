### Interrupt-check counts for a time-series `$group` of a `$top`, a union's reordered copies and a grouped transaction

`numInterruptChecks` now prints `mongod` 8.2.11's count for three more aggregate shapes that printed none.

#### Fixed

- A time-series `$group` of `$top`, `$bottom`, `$topN` or `$bottomN` is counted as the block-processing builder runs it when the output and the sort key vectorize (`buildAccumBlockExprsTopBottomN`: an undotted sort key is `getSortKeyAsc` of the field's slot) and row by row when they do not (a dotted path, an object literal). A sort of several keys still prints none.
- A `$unionWith` of a time-series collection with a `$match` behind another stage after it (`[$unionWith, $addFields, $match]`) is counted: the copies `DocumentSourceUnionWith::doOptimizeAt` makes are reordered by the sub-pipeline's own optimization, as the user's own stages are. A `$project` beside such a `$match` still prints none.
- A slot-based `$group` followed by stages that pass one document on for each, inside a transaction, is counted: the cursor stage's buffers take no grant under the transaction's own global lock, and the ticks are the same.

Partly fixes RM-1101 (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_time_series_group_of_a_top_counts_its_interrupt_checks`, `::test_a_union_whose_copies_are_reordered_counts_its_interrupt_checks`, `::test_an_sbe_group_then_project_in_a_transaction_counts_its_interrupt_checks`).
