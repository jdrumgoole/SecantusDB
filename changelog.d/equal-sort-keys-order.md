### Documents with equal sort keys come in MongoDB's order in more places

When a sort leaves ties, MongoDB returns the tied documents in an order that
follows from its plan and its sort algorithm. This server already followed it
for plain sorts, and now does for `$setWindowFields`, for a sort an index
provides and for a sort under a limit.

#### Fixed

- `$setWindowFields` sorted documents in the order they were stored, not in
  the order the query's plan reads them, so tied documents could
  swap places and take each other's running totals.
- A `$sort` with a `$limit` kept tied documents in another order than MongoDB
  when the limit was larger than what the sort was given
  (`tests/mongod_live/test_sort_ties.py`).
