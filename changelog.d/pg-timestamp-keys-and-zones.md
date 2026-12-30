### PostgreSQL server: timestamps as keys, and times in a session that is not in UTC

A timestamp's last three digits are now part of a key. In a table keyed by
`(device, ts)`, a row whose timestamp had microseconds could not be found,
updated or deleted by its key: `UPDATE ... WHERE device = 1 AND ts = '...123456'`
changed 0 rows and said nothing. Two instants within one millisecond were also
refused as duplicates. Both are fixed for primary keys, unique constraints and
indexes, foreign keys with their cascades, exclusion constraints and `ON
CONFLICT`.

The stored form of a timestamp key and of a `tstzrange` changed, so the store
format is now 17. Both servers refuse an earlier store that holds SQL tables by
name: dump it with the build that wrote it and restore it with this one.

#### Fixed

- A row keyed by a timestamp with microseconds is found, updated and deleted by
  its key, alone or as one column of several.
- Timestamps that differ only in microseconds are different keys.
- `COPY ... TO` writes a `timestamptz` with its zone's offset, and dates and
  times in the session's `DateStyle`.
- `json_build_object`, `to_json`, `row_to_json`, `json_agg` and their `jsonb`
  forms write a `timestamptz` in the session's zone. A whole row's was the wrong
  instant.
- A table's row read as one value (`SELECT t FROM t`) holds the right instants
  in a session that is not in UTC.
- A `tstzrange` keeps its instants through `COALESCE`, `CASE`, `UPDATE`,
  `unnest`, the set operators, `range_merge`, the range aggregates, `lower` and
  `upper`, and as a binary parameter. Each shifted the bounds by the session's
  offset.
- `lower(r)` and `upper(r)` of a range column are its bounds. They answered the
  range's text.
- `ALTER TABLE ... ADD PRIMARY KEY (b, a)` keeps the declared order for the
  catalogs.
- A duplicate key in a partitioned table names the partition's own index.
