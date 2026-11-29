### FTDC archive files carry mongod's periodic metadata

Each `diagnostic.data` archive file written by `secantusd-mdb` now follows
its metadata with the periodic metadata document mongod 8.2.11 writes there.

#### Fixed

- After each file's `type: 0` metadata the archive holds a `type: 2`,
  `count: 0` document: `getParameter` of every parameter settable at
  runtime and `getClusterParameter: "*"`, each between its `start` and
  `end` stamps, as mongod writes it. Updates holding only what changed
  are still not written (RM-690 stays open for them).

Fixes part of RM-690 (tests/backlog/test_rm_219_diag_query_settings.py::test_the_archive_records_the_parameters)
