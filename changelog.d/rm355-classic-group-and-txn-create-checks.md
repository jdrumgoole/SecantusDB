### A classic `$group` behind an `_id` query and a transaction's `create` count their interrupt checks as mongod does

pymongo's `count_documents` over an `_id` point query, and any classic `$group` or `$count` with no stage before it, now read through the cursor stage as mongod's classic engine does: one more global lock and execution ticket, and the checks that go with them, with or without `readConcern.afterClusterTime`. Inside a transaction the same pipelines count as mongod's do, the cursor stage's lock being a recursive acquisition there, and a transaction's `create` prints its interrupt checks.

#### Fixed

- RM-355: `test_a_count_after_cluster_time_counts_its_interrupt_checks`, `test_a_classic_group_over_an_id_point_query_counts_its_cursor_stage`, `test_a_transactions_create_counts_its_interrupt_checks` and the committed-transaction row of `test_a_transactions_first_statement_over_a_stored_row_reads_it_twice`.
