# Geospatial

`secantusd-mdb` supports MongoDB's geospatial query operators, the `$geoNear`
aggregation stage, and `2dsphere` and `2d` indexes, as `mongod` 8.2 does. This
page is the reference for them; [Indexes](indexes.md) covers the other index
kinds.

## Operators

| Operator | Shapes it takes | Needs a geo index | Notes |
|---|---|---|---|
| `$geoWithin` | `$geometry` (GeoJSON), `$box`, `$polygon`, `$center`, `$centerSphere` | no | Containment. Uses a geo index when there is one. |
| `$geoIntersects` | `$geometry` only | no | Any other shape is error 2, `$geoIntersect not supported with provided geometry`. |
| `$near` | GeoJSON point or legacy pair, with `$maxDistance` / `$minDistance` | **yes** | Results are ordered nearest first. |
| `$nearSphere` | GeoJSON point or legacy pair, with `$maxDistance` / `$minDistance` | **yes** | As `$near`, always spherical. |

`$near` and `$nearSphere` without a geo index on the field are error 291,
`unable to find index for $geoNear query`, as on `mongod`.

`explain` shows which path a query took:

| Query | Winning plan |
|---|---|
| `$near` / `$nearSphere` on a `2dsphere` index | `GEO_NEAR_2DSPHERE` |
| `$near` on a `2d` index | `GEO_NEAR_2D` |
| `$geoWithin` / `$geoIntersects` with a geo index | `FETCH` over `IXSCAN` |
| `$geoWithin` / `$geoIntersects` without one | `COLLSCAN` |

## `$geoNear` aggregation stage

```python
pipeline = [
    {
        "$geoNear": {
            "near": {"type": "Point", "coordinates": [0.0, 51.5]},
            "distanceField": "distance",
            "key": "loc",
            "maxDistance": 500,          # metres, for a GeoJSON point
            "query": {"category": "A"},  # an ordinary filter
            "includeLocs": "matchedLoc", # copy the matched location to this field
        }
    }
]
```

`$geoNear` needs a `2dsphere` or `2d` index on the `key` field (error 291
without one). Its output is ordered by distance, nearest first, with the
distance in `distanceField`.

## Index types

### `2dsphere`

```python
coll.create_index([("loc", "2dsphere")])
```

For GeoJSON data and calculations on a sphere. An indexed field holds a
GeoJSON object (`Point`, `LineString`, `Polygon` and the multi- and
collection types) or a legacy coordinate pair read as `[longitude, latitude]`.

The index keys are `mongod`'s: S2 cell ids, a point by its leaf cell and any
other shape by a covering of cells. The server uses the same S2 algorithms
`mongod` 8.2 does, so an index scan returns documents in the order `mongod`
returns them.

### `2d`

```python
coll.create_index([("loc", "2d")])
```

For legacy `[x, y]` coordinate pairs on a plane. This is the index for flat
coordinates that are not longitude and latitude, such as positions on a game
map. A `2d` index holds points only; each is keyed by its geohash.

| Option | Default | Meaning |
|---|---|---|
| `min`, `max` | -180, 180 | The coordinate range. A point outside it is refused with error 13027, `point not in interval of [ min, max ]`. |
| `bits` | 26 | Geohash precision, 1 to 32 |

```python
coll.create_index([("pos", "2d")], min=0, max=1000, bits=20)
```

### Compound geo and scalar

```python
coll.create_index([("loc", "2dsphere"), ("category", 1)])
```

Useful when queries combine a geo predicate with an equality on another
field.

## Distance units

The unit of `$maxDistance` and `$minDistance` depends on how the point is
written, as on `mongod`:

| Point given as | Operator | Unit |
|---|---|---|
| GeoJSON `$geometry` | `$near` / `$nearSphere` | metres |
| Legacy `[x, y]` pair | `$near` (a `2d` index) | the coordinates' own units |
| Legacy `[x, y]` pair | `$nearSphere` | radians |

The legacy spherical case is the surprising one. To convert metres to
radians, divide by the Earth's radius in metres (6,378,100). `$centerSphere`
takes its radius in radians too. Use the GeoJSON form to work in metres
throughout.

## Stored shapes

| Shape | Example | Index |
|---|---|---|
| GeoJSON `Point` | `{type: "Point", coordinates: [lng, lat]}` | `2dsphere` |
| GeoJSON `LineString` | `{type: "LineString", coordinates: [[lng, lat], …]}` | `2dsphere` |
| GeoJSON `Polygon` | `{type: "Polygon", coordinates: [[[lng, lat], …]]}` | `2dsphere` |
| Legacy pair | `[10.0, 20.0]` | `2d`, `2dsphere` (read as `[lng, lat]`) |
| Legacy embedded document | `{lng: 10.0, lat: 20.0}` | `2d`, `2dsphere` |

With a geo index on the field, a document whose value there is not a valid
shape is refused at insert, update or index build. On a `2dsphere` index the
error is 16755, `Can't extract geo keys`, followed by the reason, for example
`Longitude/latitude is out of bounds, lng: 500 lat: 1`.

## Worked example

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as srv:
    client = MongoClient(srv.uri)
    coll = client["app"]["places"]

    # Insert some restaurants in central London.
    coll.insert_many([
        {"_id": 1, "name": "The Fox",  "loc": {"type": "Point", "coordinates": [-0.1276, 51.5072]}},
        {"_id": 2, "name": "Borough",  "loc": {"type": "Point", "coordinates": [-0.0900, 51.5050]}},
        {"_id": 3, "name": "Camden",   "loc": {"type": "Point", "coordinates": [-0.1426, 51.5395]}},
        {"_id": 4, "name": "Greenwich","loc": {"type": "Point", "coordinates": [ 0.0098, 51.4769]}},
    ])
    coll.create_index([("loc", "2dsphere")])

    # All restaurants within 5 km of Trafalgar Square.
    cursor = coll.find({
        "loc": {
            "$near": {
                "$geometry": {"type": "Point", "coordinates": [-0.1280, 51.5080]},
                "$maxDistance": 5000,  # meters
            }
        }
    })
    for doc in cursor:
        print(doc["name"])

    # Same query as aggregation with distance attached.
    pipeline = [{
        "$geoNear": {
            "near": {"type": "Point", "coordinates": [-0.1280, 51.5080]},
            "distanceField": "metres",
            "key": "loc",
            "maxDistance": 5000,
        }
    }]
    for doc in coll.aggregate(pipeline):
        print(f"{doc['name']}: {doc['metres']:.0f} m")

    # $geoWithin a polygon.
    westminster = {
        "type": "Polygon",
        "coordinates": [[
            [-0.14, 51.49], [-0.12, 51.49],
            [-0.12, 51.52], [-0.14, 51.52],
            [-0.14, 51.49],
        ]],
    }
    inside = list(coll.find({"loc": {"$geoWithin": {"$geometry": westminster}}}))
```

## Not supported

- **`geoHaystack` indexes.** Removed from MongoDB in 5.0; `createIndexes`
  answers error 67, `GeoHaystack indexes cannot be created in version 5.0 and
  above`.
- **The `geoSearch` command.** Removed from MongoDB with them; error 59,
  `no such command: 'geoSearch'`.
