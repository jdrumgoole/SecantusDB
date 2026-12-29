### MongoDB: counting a pipeline's work took more memory than its work

#### Fixed

- The yield counts of the slow-query log and `explain` were worked out by
  running a pipeline's stages again over copies of its documents, several times
  their size. Past 8 MB of documents they are not counted, and the log line
  prints none.
- `listCollections` gave a time-series collection a `uuid`. mongod gives it
  none.
