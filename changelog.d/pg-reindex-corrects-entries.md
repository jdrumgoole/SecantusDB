### REINDEX repairs an index on the PostgreSQL server

`REINDEX` reported success and left the index's stored entries as they were,
so an index that had lost entries went on missing rows. It now brings each
index to exactly the entries its rows give it, for `REINDEX TABLE`, `INDEX`,
`SCHEMA` and `DATABASE`, primary keys included. An index on a function that
was replaced takes the new function's values. A unique index over rows that
share a key is refused with `could not create unique index`, naming the key,
and left as it was; remove the duplicate and run `REINDEX` again.

#### Fixed

- `secantus-storage`: `Storage::correct_index` compares an index with its
  documents in one snapshot and writes the difference.
- `secantus-pg`: every form of `REINDEX` of a user table runs it.
