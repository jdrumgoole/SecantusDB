### Rust MongoDB server: a near query on a bare GeoJSON point has mongod's `queryShapeHash`

`explain` and query stats now give `{p: {$near: {type: "Point", coordinates: [x, y]}}}`
the query shape mongod 8.2.11 does. mongod writes the GeoJSON object once
for each of its `type`, `coordinates` and `crs` members, so the shape it
hashes repeats it; `secantusd-mdb` gave no hash at all.

#### Fixed

- A `$near` / `$nearSphere` on a GeoJSON point written without `$geometry`,
  in either member order, with an extra member, a `$minDistance` /
  `$maxDistance` beside it, or with no `type`, hashes as mongod does.
- So do a `$geoNear` query operator, `$uniqueDocs`, a legacy point with a
  third number, and a `$geometry` with no `type`, which also had no hash.

Fixes RM-1035 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_bare_geojson_near_has_mongods_query_shape_hash)
