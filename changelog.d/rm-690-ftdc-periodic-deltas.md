### FTDC archives record each parameter change

`secantusd-mdb` now captures FTDC's periodic metadata on mongod 8.2.11's
schedule, and writes what changed since the last capture to
`diagnostic.data`.

#### Added

- `diagnosticDataCollectionMetadataCaptureFrequency` (default 300, at least
  1, settable at startup and at runtime): how many samples apart the
  periodic metadata is captured. A new value counts from the next capture.
  It answered 72.
- `--setParameter` takes `diagnosticDataCollectionPeriodMillis` at startup
  too, with mongod's refusals.

#### Fixed

- A capture that finds a changed server or cluster parameter writes a
  `type: 2` document, its `count` going up, with only the changed fields of
  the collectors that changed. One that finds no change writes nothing.
- A full archive file is closed with its chunk in progress and the next
  opened at once; the new file's whole periodic metadata (`count: 0`) comes
  at the next capture. The next file waited for the next sample, and its
  periodic metadata was written as it opened.
- The periodic metadata follows the sample that triggers its capture, and
  its `_id` is its `start`.

Fixes RM-690, in part (tests/backlog/test_rm_219_diag_query_settings.py::test_the_archive_records_each_parameter_change, tests/backlog/test_rm_219_diag_query_settings.py::test_the_capture_frequency_is_a_parameter)
