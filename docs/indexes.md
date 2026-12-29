# Indexes

`secantusd-mdb` builds the index kinds `mongod` 8.2 builds, except text
indexes, and its query planner uses them as `mongod`'s does. `explain` reports
the plan in `mongod`'s format, so the way to check that a query uses an index
is the one you already know. This page describes each index kind, what the
planner does with it, and how to verify it.

| Index | Supported |
| --- | --- |
| Single field, compound, mixed direction | yes |
| Multikey (over an array field) | yes |
| Unique | yes |
| Sparse | yes |
| Partial (`partialFilterExpression`) | yes |
| TTL (`expireAfterSeconds`) | yes |
| Hashed | yes |
| Wildcard (`$**`, `wildcardProjection`) | yes |
| `2d`, `2dsphere` | yes; see [Geospatial](geospatial.md) |
| Hidden | yes |
| Collation | yes |
| Text (`textIndexVersion` 3) | yes; see [Text indexes](#text-indexes) |

## Creating indexes

The standard `pymongo` API:

```python
coll.create_index("email", unique=True)
coll.create_index([("a", 1), ("b", -1)], name="ab_compound")
coll.create_index("status", partialFilterExpression={"active": True})
coll.create_index("createdAt", expireAfterSeconds=3600)
```

The storage layout is `mongod`'s. Each collection is a WiredTiger table of
documents keyed by RecordId, and each index, the `_id` index included, is a
WiredTiger table of its own that maps KeyString keys to RecordIds.

## What a query can use

The examples below show the winning plan's stages, read from
`cursor.explain()["queryPlanner"]["winningPlan"]`.

### Single-field and compound indexes

Equality, `$in` and range predicates (`$gt` / `$gte` / `$lt` / `$lte`) become
index bounds. A compound index serves a filter on a leading prefix of its
fields, and the order of the fields in the filter does not matter. Fields may
have any mix of directions.

```python
coll.create_index("n")
coll.create_index([("m", 1), ("n", -1)])

coll.find({"n": {"$gte": 80, "$lt": 100}})   # FETCH <- IXSCAN n_1
coll.find({"m": 1, "n": 5})                   # FETCH <- IXSCAN m_1_n_-1
```

When more than one index could serve a query, the plans that lost are listed
in `rejectedPlans`.

### Partial indexes

Only documents that match `partialFilterExpression` get an index entry. The
planner uses the index only when the query implies the filter:

```python
coll.create_index("n", partialFilterExpression={"status": "active"})

coll.find({"status": "active", "n": 5})   # IXSCAN: the query implies the filter
coll.find({"n": 5})                        # COLLSCAN: it does not
```

Implication covers operators too: a query with `{n: {$gt: 20}}` implies a
partial filter of `{n: {$gt: 10}}`.

### Sparse indexes and `$exists`

A sparse index has no entry for a document that lacks the indexed field. A
field that is present with the value `null` still gets one.

```python
coll.create_index("phone", sparse=True)

coll.find({"phone": {"$exists": True}})    # FETCH <- IXSCAN phone_1
coll.find({"phone": {"$exists": False}})   # COLLSCAN
coll.find().sort("phone", 1)               # SORT <- COLLSCAN
```

`{$exists: false}` cannot use a sparse index, because the matching documents
are the ones it leaves out. A sparse index cannot provide a sort order for a
whole collection for the same reason. Both match `mongod`.

### Multikey indexes

A document whose indexed field holds an array contributes one index entry per
array element. The same applies to a dotted path into an array of
subdocuments:

```python
coll.create_index("tags")
coll.insert_one({"tags": ["python", "go"]})
coll.find({"tags": "python"})                 # IXSCAN tags_1, isMultiKey: true

coll.create_index("prices.owner_id")
coll.insert_one({"prices": [{"owner_id": 1}, {"owner_id": 2}]})
coll.find({"prices.owner_id": 2})             # IXSCAN prices.owner_id_1
```

`explain` reports `isMultiKey: true` and `multiKeyPaths` on the `IXSCAN`
stage. `listIndexes` does not show the flag, as on `mongod`.

A unique multikey index treats two documents as duplicates when they share
any one key: `{tags: ["a", "b"]}` and `{tags: ["b", "c"]}` collide on `"b"`
(error 11000).

### Hashed indexes

```python
coll.create_index([("k", "hashed")])
coll.find({"k": 5})              # FETCH <- IXSCAN k_hashed
coll.find({"k": {"$gt": 5}})     # COLLSCAN: a hash has no range order
```

One hashed field may be part of a compound index. A hashed index cannot be
unique (error 16764) and a document with an array under the hashed field is
refused (error 16766), both as on `mongod`.

### Wildcard indexes

```python
coll.create_index([("$**", 1)])
coll.find({"a.b": 5})            # FETCH <- IXSCAN $**_1
```

`wildcardProjection` limits the fields the index covers.

## Sort

A sort is read from an index, with no `SORT` stage, when the sort pattern
matches the index's key pattern or its exact reverse:

```python
coll.create_index("n")
coll.create_index([("m", 1), ("n", -1)])

coll.find().sort("n", -1)                    # IXSCAN n_1, direction: backward
coll.find().sort([("m", 1), ("n", -1)])      # IXSCAN m_1_n_-1, forward
coll.find().sort([("m", -1), ("n", 1)])      # IXSCAN m_1_n_-1, backward
```

Otherwise the plan has a `SORT` stage. A `SORT` followed by a limit is a
top-k sort (`limitAmount` in `explain`).

## Hints

`hint` is accepted by `find`, `aggregate`, `count`, `distinct`, `update`,
`delete` and `findAndModify`.

| Hint value | Behaviour |
| --- | --- |
| An index name | Use that index |
| A key pattern that matches an index | Use that index |
| `{$natural: 1}` | Collection scan, in insertion order |
| `{$natural: -1}` | Collection scan, in reverse insertion order |

A hint that names no index is error 2 (`BadValue`), `hint provided does not
correspond to an existing index`. So is the **string** `"$natural"`: MongoDB
accepts `$natural` only as a document. `pymongo`'s `.hint("$natural")` sends
the string; use `.hint([("$natural", 1)])`.

## TTL indexes

`expireAfterSeconds` works as on `mongod`: a background TTL monitor deletes
documents whose indexed date is older than `now - expireAfterSeconds`. It
runs every 60 seconds by default.

| Control | Effect |
| --- | --- |
| `setParameter ttlMonitorSleepSecs` | Changes the interval without a restart |
| `setParameter ttlMonitorEnabled` | Switches the monitor off or on |
| `serverStatus().metrics.ttl.passes` | Counts completed passes; `deletedDocuments` counts deletions |
| `secantusAdmin.pruneTtl` (on `admin`) | Runs a pass immediately and replies `{pruned: <n>, ok: 1}` |

```python
import datetime as dt
from pymongo import MongoClient

client = MongoClient("mongodb://127.0.0.1:27017")
coll = client["db"]["events"]
coll.create_index("createdAt", expireAfterSeconds=60)
coll.insert_one({"createdAt": dt.datetime.now(dt.UTC)})
# The document is deleted by the first monitor pass after it turns 60 seconds old.

client.admin.command("secantusAdmin.pruneTtl")   # or force a pass now
```

A document without the indexed field, or with a value there that is not a
date, never expires.

## explain

`explain` reports the plan `mongod` 8.2.11 reports:

```python
plan = coll.find({"n": 5}).explain()["queryPlanner"]["winningPlan"]
# {"stage": "FETCH",
#  "inputStage": {"stage": "IXSCAN", "keyPattern": {"n": 1}, "indexName": "n_1",
#                 "isMultiKey": False, "direction": "forward",
#                 "indexBounds": {"n": ["[5, 5]"]}, ...}}
# With no usable index: {"stage": "COLLSCAN", "direction": "forward", ...}
```

The output has `indexBounds`, the residual filter, `rejectedPlans`,
`EXPRESS_IXSCAN` for a point lookup through a unique index,
`PROJECTION_COVERED` for a covered query, and the stages `count`, `distinct`,
`update`, `delete` and `findAndModify` have of their own. `executionStats`
counts the keys and documents the plan examines. An `aggregate` is explained
the same way, including `EQ_LOOKUP` for a `$lookup`.

## Geospatial indexes

`2dsphere` and `2d` indexes serve `$geoWithin`, `$geoIntersects`, `$near`,
`$nearSphere` and the `$geoNear` stage. See [Geospatial](geospatial.md).

```python
coll.create_index([("loc", "2dsphere")])               # GeoJSON, spherical
coll.create_index([("loc", "2d")])                     # legacy [x, y] pairs, planar
coll.create_index([("loc", "2dsphere"), ("cat", 1)])   # compound geo + scalar
```

## Natural order

A `find` with no sort that runs as a collection scan returns documents in
RecordId order, which is insertion order. A query that runs through an index
returns them in the index's order. Neither is a guarantee to rely on, on this
server or on `mongod`: add a `sort` when the order matters.

## Collation

A collation given to `createIndexes` makes the index store collation keys for
strings, so strings that are equal under the collation share a key. Collation
uses ICU 57.1, the version `mongod` links, so locale tailoring, `strength`,
`caseLevel`, `caseFirst`, `backwards` and `numericOrdering` behave as on
`mongod`.

```python
ci = {"locale": "en", "strength": 2}
coll.create_index("name", collation=ci)

coll.find({"name": "alice"}, collation=ci)   # IXSCAN; matches "alice" and "Alice"
coll.find({"name": "alice"})                 # COLLSCAN
coll.find(collation=ci).sort("name", 1)      # IXSCAN, no SORT stage
coll.find().sort("name", 1)                  # SORT <- COLLSCAN
```

The rules are `mongod`'s:

- **A string comparison uses the index only when the query's collation is the
  index's.** A query with no collation, or with a different one (strength 3
  against a strength-2 index), does not use it for strings. Comparisons with
  values that are not strings, such as numbers, do not depend on collation
  and can still use the index.
- **A sort on a string field** is read from the index only when the
  collations match.
- **Several indexes on one field with different collations** can coexist
  (give them different names). The planner uses the one whose collation
  matches the query.
- **A unique index with a collation** enforces uniqueness under the
  collation: `"Alice"` and `"alice"` collide in a strength-2 unique index
  (error 11000).

`numericOrdering` works in sorts and in indexes: with
`{"locale": "en", "numericOrdering": True}`, `"a9"` sorts before `"a10"`.

## Text indexes

A collection has one text index at most, over any of its string fields:

```python
coll.create_index(
    [("title", "text"), ("body", "text")],
    weights={"title": 10},
    default_language="english",
)
hits = coll.find(
    {"$text": {"$search": 'coffee "flat white" -decaf'}},
    {"score": {"$meta": "textScore"}},
).sort([("score", {"$meta": "textScore"})])
```

The words are split, lower-cased, stripped of diacritics, freed of stop words
and stemmed as `mongod` 8.2 does it, for the fifteen languages it has and for
`none`, so the terms, the documents found and their scores are `mongod`'s.
`weights`, `default_language`, `language_override`, a wildcard
(`{"$**": "text"}`), and fields before and after the text ones are supported;
`$search` takes words, `"phrases"` and `-negations`, with `$language`,
`$caseSensitive` and `$diacriticSensitive`. The index is stored as `mongod`
stores it, so either server opens a store the other wrote.

## Vector search indexes

`$vectorSearch` and its indexes work as MongoDB Atlas documents them. (A
self-managed `mongod` hands them to a second process, `mongot`; here the
server does the work itself.)

```python
from pymongo.operations import SearchIndexModel

docs.create_search_index(SearchIndexModel(
    name="by_meaning",
    type="vectorSearch",
    definition={"fields": [
        {"type": "vector", "path": "embedding", "numDimensions": 384,
         "similarity": "cosine"},
        {"type": "filter", "path": "team"},
    ]},
))
docs.aggregate([
    {"$vectorSearch": {
        "index": "by_meaning", "path": "embedding",
        "queryVector": question, "filter": {"team": "support"},
        "numCandidates": 200, "limit": 10,
    }},
    {"$project": {"title": 1, "score": {"$meta": "vectorSearchScore"}}},
])
```

- `similarity` is `cosine`, `euclidean` or `dotProduct`. A vector is an array
  of numbers or a BSON binary vector of `float32`, `int8` or packed bits
  (packed bits with `euclidean` alone), of up to 8,192 dimensions.
- `numCandidates` searches an HNSW graph and `exact: true` compares every
  vector. The graph takes `hnswOptions` (`maxEdges`, `numEdgeCandidates`);
  `quantization` is accepted and listed, and the vectors are kept whole.
- `filter` takes the fields the index names with `"type": "filter"`.
- An index is maintained by the writes themselves, so a search sees every
  write that came before it. On a collection of more than 2,000 documents a new
  index is built in the background: `list_search_indexes()` shows it as
  `BUILDING`, then `READY`.
- Refused by name: an index on a view or a clustered collection, `autoEmbed`
  fields, and nested vectors.

## Not supported

- **Text indexes of version 1 or 2.** `createIndexes` with
  `textIndexVersion: 1` or `2` is error 67. Version 3, the default, is the one
  `mongod` has made since 3.2.
- **Atlas Search indexes.** `createSearchIndexes` of the type `search`, the
  default, answers as a `mongod` without Atlas does.
