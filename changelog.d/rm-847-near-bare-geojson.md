### Rust MongoDB server: a near query reads a bare GeoJSON point

`{loc: {$nearSphere: {type: "Point", coordinates: [5, 5]}}}`, a GeoJSON
point with no `$geometry`, was refused. `$near`, `$nearSphere` and
`$geoNear` now read their operand as mongod 8.2.11 does: a legacy or
GeoJSON point with its distances beside it (in metres for a GeoJSON
point), and otherwise a `$geometry` document.

#### Fixed

- **A `$near`, `$nearSphere` or `$geoNear` on a bare GeoJSON point is a
  near query**, planned over a `2dsphere` index. Fixes RM-847
  (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_near_sphere_on_a_bare_geojson_point_is_a_near_query).
- **A malformed near operand gets mongod's error**: the argument it names,
  16893 and 16894 for a bad `$minDistance`, 18522 for a negative third
  number, and a refusal of a legacy point under `$geometry`. Fixes RM-1033
  (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_near_operand_is_refused_as_mongod_refuses_it).
- **The `$geoNear` query operator is explained as a near query**, and near
  queries with distances beside the point have mongod's plan cache key.
  Fixes RM-1034
  (tests/backlog/test_rm_geo_wildcard_plans.py::test_geo_near_and_its_distances_are_planned_and_keyed_as_near).
