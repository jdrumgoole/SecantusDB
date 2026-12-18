### Window functions count their memory as mongod's own do

`explain`'s `maxFunctionMemoryUsageBytes` and `maxTotalMemoryUsageBytes` for a
`$setWindowFields` now give mongod 8.2.11's figures for every window function
and every window shape tried. The memory budget,
`internalDocumentSourceSetWindowFieldsMaxMemoryBytes`, reads the same figures.
So the windows this server refuses under a low budget are now the ones mongod
refuses.

The figures were checked against mongod 8.2.11 for Windows: 432 cases agree,
where 339 differed before. They cover 17 functions over five sliding windows,
four growing windows, `$linearFill`, `$documentNumber` and `$rank`, each over
ints, strings, and mixed values with nulls and missing fields. Linux sizes
follow from the same layout table and are checked by CI against Linux mongod.

#### Fixed

- A window that drops documents now runs each function at its own size. Before,
  `$addToSet`, `$setUnion`, `$concatArrays`, `$firstN` / `$lastN`, `$minN` /
  `$maxN`, `$top` / `$bottom` and their N forms, `$median` and `$percentile`
  were each sized as a `$sum`. Each now counts what it keeps of every value
  beside its executor's queue, as its mongod class does (r8.2.11). For
  example, over `[-1, 1]` and twelve documents on Linux, `$addToSet` is now 256
  bytes, not 360, and `$top` 2436, not 1552.
- A string in a `$sum`'s or `$stdDevPop`'s window is counted once, not twice.
- A `$push`'s function no longer counts a missing value; its executor's queue
  still does.
- A `$stdDevPop` / `$stdDevSamp` counts its two running sums only from its
  second value on. Over one document it is now 136 bytes on Linux, not 488.
- A `$median` or `$percentile` over a growing window merges its digest after
  each answer, as mongod's does. Up to the current document of twelve it is
  now 440 bytes on Linux, not 384. A value that is not a number leaves the
  size as it was.
- The partition cache now holds the documents mongod's does:
  - a `$linearFill` keeps only back to the last document with a value (573
    bytes for twelve, not the whole partition);
  - a `$first` or `$last` with no lower bound keeps everything from the
    partition's start;
  - a window ending before the current document (`[-3, -1]`) keeps the last
    document it read until the next has been read;
  - a `$documentNumber` caches its documents with the sort key their `$sort`
    gave them, as `$rank` does, not with the empty key.

Fixes RM-10050
(`tests/backlog/test_rm_windows_memory_figures.py::test_a_sliding_window_counts_the_function_it_runs`,
`::test_a_growing_window_counts_what_its_answers_left`) and RM-10051
(`::test_a_window_stage_counts_the_documents_it_caches`).
