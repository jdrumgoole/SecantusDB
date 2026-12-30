### A query's cost follows its size, and polygons are read as mongod reads them, on the Rust MongoDB server

Some small filters could hold a CPU core or use up memory, and `maxTimeMS` did
not stop them while they were being read and planned. Each now does work in step
with its size, and stops when its time is up. The same work showed polygons
that were taken though their rings overlap, and points and shapes on an edge
that fell on the wrong side of it.

#### Fixed

- Equality with an array on k fields of a compound index built 2^k keys before
  the index was opened: 19 fields could exhaust memory. Now one key at a time.
- A compound `2d` index multiplied the arrays in its other fields together when
  it was read. It has one entry a document, as in `mongod`, and filters on it.
- Thousands of rings in one GeoJSON polygon overflowed the stack and ended the
  server.
- `maxTimeMS` and `killOp` stop a query while its geometry is parsed and its
  plans are made.
- **Polygons whose holes overlap, nest, repeat an edge or lie outside the first
  ring are refused**, with `mongod`'s messages. They were taken and answered.
- `$geoWithin` and `$geoIntersects` decide a point, line or polygon on the edge
  of another by S2's own rules. Shapes that share an edge gave wrong documents.
- `$limit` and `$skip` refuse a number that does not fit 64 bits; `$limit:
  1e308` was taken.
- Errors print a number as `mongod` does (`9.8` as `9.800000000000001`).
- Tests: `tests/mongod_live/test_bounded_work.py`.
