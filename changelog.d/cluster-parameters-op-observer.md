### A direct write to `config.clusterParameters` takes effect at once

`secantusd-mdb` keeps its cluster parameters in memory as `mongod` does: read
at startup, and changed as each write to `config.clusterParameters` commits.
Until now a query setting deleted from the collection went on rejecting its
query until the next start.

#### Fixed

- A document inserted, updated or deleted in `config.clusterParameters`, or
  the collection dropped, changes the query settings, `defaultMaxTimeMS` and
  `changeStreamOptions` as it commits. As on `mongod` 8.2.11, a document
  whose `clusterParameterTime` is not a timestamp is ignored (at startup
  too), and a rename of the collection changes nothing until the next start.
- `$querySettings`, `getClusterParameter` and `serverStatus.querySettings`
  answer from the parameters in effect, not from the collection;
  `serverStatus` keeps its counts when the settings are cleared, as
  `mongod` does.
- Fixes RM-418 (`tests/backlog/test_rm_418_direct_cluster_parameter_write.py::test_a_direct_delete_of_the_query_settings_lifts_them`,
  `test_each_direct_write_changes_the_parameters_as_mongods_does`,
  `test_a_start_ignores_a_parameter_without_a_time`).
