### Vector indexes find more of the nearest rows, and one built late misses none

A search through an HNSW index now carries four nodes down each layer of the
graph where pgvector carries one, so it starts less often in the wrong cluster
of vectors. Over 100,000 clustered vectors of 128 dimensions, a search with
`hnsw.ef_search = 10` finds about 87 % of the ten nearest where it found 78 %,
and one with 40 finds 98 % where it found 95 %. Existing indexes gain nearly
all of that without being built again.

Writes to an indexed vector column cost less, on both servers. What a write
changes in the graph stays in memory instead of being dropped, and VACUUM no
longer empties that memory. An `UPDATE` or `DELETE` by key with a further
condition (`WHERE id = $1 AND n <> 2`) no longer reads the whole table to count
its rows for the statistics views.

A `CREATE INDEX ... USING hnsw` or `REINDEX` inside a transaction with an older
snapshot left out rows other transactions had committed since, and later
searches missed them. Build an index made that way again with `REINDEX`.

#### Added

- `secantus-storage`: `Storage::index_within_snapshot` and
  `Storage::rows_held`.

#### Fixed

- `secantus-storage`: a vector index is built over every row its table holds,
  and the transaction that built it behind others' commits does not read
  through it, as PostgreSQL's `indcheckxmin` has it.
- `secantus-storage`: the first row written to a vector index in a table made
  by `Storage::start_new_table` was refused with "a vector index is damaged".
- `secantus-storage`: the check behind `validate` and `--repair` reads a SQL
  vector index as the graph it is. It took one for a list of entries and
  called it wrong.
- `secantus-pg`: `pg_stat_all_indexes` counts the index scan of a key lookup
  with further conditions, which was counted as a sequential scan.

#### Changed

- `secantus-vector`: searches and inserts keep four nodes on each layer above
  the one they are for.
- `secantus-storage`: the graph kept in memory is written through as a change
  commits, also beside other writers and while a vacuum runs.
- `secantus-pg`: the saved state of a table's pages is one binary value, which
  takes far less of each checkpoint. A store saved by an earlier version is
  read, and its pages are worked out from its rows once.
