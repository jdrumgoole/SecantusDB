### A malformed leading-pair `Polygon` is refused with mongod's own code, not a generic one

When a `2dsphere` index keys a GeoJSON `Polygon` whose first two coordinates
are a finite pair, `secantusd-mdb` now matches `mongod` 8.2's exact refusal:
code `16756` (`Unable to generate keys for (likely malformed) geometry: …`)
or `9911928` with an empty message, rather than always reporting the generic
`16755`. The geo-index value refusals and legacy `$near` / `$nearSphere` /
`$geoNear` centre parsing were reimplemented behind one module and checked
case-for-case against a running `mongod` 8.2.

#### Fixed

- Inserting a document whose `2dsphere`-indexed field is a `Polygon` with a
  finite leading coordinate pair returned code `16755` where `mongod` returns
  `16756` or `9911928`; the key-extraction refusal now carries the code and
  message `mongod` emits for each shape.

- Legacy `$near` / `$nearSphere` / `$geoNear` centre parsing and `2d`/`2dsphere`
  key-extraction refusals are consolidated, preserving every existing code and
  message (verified by `tests/mongod_live/` geo cases and the WiredTiger-backed
  `geo_queries_wt` / `geo_edges_wt` suites against a running `mongod` 8.2.11
  and 8.2.12).
