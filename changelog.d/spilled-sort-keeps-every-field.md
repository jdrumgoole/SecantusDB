### A sort that goes to disk returns whole documents

A `$sort` whose documents pass the 100 MB memory budget writes them to disk
and reads them back. When the documents came from a stage that builds new
ones, such as `$group`, the server wrote only the fields the pipeline read
from the collection, not the fields the stage had made. The documents came
back with those fields missing, often as `{}`, and nothing reported an error.
Sorts that stayed in memory were always right, and the collection's own data
was never touched.

#### Fixed

- `secantus-core`: a spilled `$sort` behind `$group`, `$sortByCount`,
  `$bucket`, `$replaceRoot`, `$facet` or any other stage that makes documents
  of its own keeps every field, and behind `$set` and `$unwind` also the
  fields those wrote
  (`tests/mongod_live/test_spilled_sort_fields.py`).
- `secantus-commands`: `{$meta: "sortKey"}` behind a `$setWindowFields` with a
  `sortBy` gives the window's key when the documents ahead of it had none,
  as behind a `$group` or a `$redact`
  (`tests/mongod_live/test_window_sort_key_over_keyless.py`).
