# Aggregation

`aggregate` runs a MongoDB pipeline against a collection (or, with
`aggregate: 1`, against the database for `$documents`, `$currentOp` and
`$changeStream`). Stages run in order; each receives the documents the
previous one produced. Behaviour is held to `mongod` 8.2, including error
codes and messages.

The complete lists are in the [MongoDB server reference](mongodb-reference.md):
[stages](mongodb-reference.md#aggregation-stages),
[`$group` accumulators](mongodb-reference.md#group-accumulators),
[window functions](mongodb-reference.md#window-functions-setwindowfields) and
[expression operators](mongodb-reference.md#expression-operators). This page
covers what is worth knowing beyond the names.

```python
from pymongo import MongoClient

client = MongoClient("mongodb://127.0.0.1:27017/")
orders = client["shop"]["orders"]
orders.insert_many([
    {"customer": "ann", "total": 30, "status": "paid"},
    {"customer": "ann", "total": 12, "status": "paid"},
    {"customer": "bob", "total": 50, "status": "open"},
])

pipeline = [
    {"$match": {"status": "paid"}},
    {"$group": {"_id": "$customer", "spent": {"$sum": "$total"}}},
    {"$sort": {"spent": -1}},
]
print(list(orders.aggregate(pipeline)))   # [{'_id': 'ann', 'spent': 42}]
```

## Stage notes

| Stage | Notes |
| --- | --- |
| `$match` | The same matcher as `find`. A leading `$match` is planned like a `find` filter and can use an index (`IXSCAN` in `explain`). |
| `$sort` | An index that provides the order is walked instead of sorting. `$sort` followed by `$limit` runs as one top-k sort (`explain` shows a `SORT` stage with `limitAmount`). |
| `$project`, `$addFields` / `$set`, `$unset` | Inclusion, exclusion and computed fields. `"$$REMOVE"` as a computed value removes the field. |
| `$unwind` | Path string, or the document form with `preserveNullAndEmptyArrays` and `includeArrayIndex`. |
| `$group` | See [`$group` accumulators](#group-accumulators) below. |
| `$lookup` | The `localField` / `foreignField` form, the `let` / `pipeline` form, and both together. With an index on the foreign field, `explain` reports `EQ_LOOKUP` with `strategy: "IndexedLoopJoin"`. |
| `$unionWith` | `{$unionWith: "coll"}` or `{$unionWith: {coll, pipeline}}`. The input's documents come first, then the other collection's; nothing is deduplicated. |
| `$merge` | `into` is a collection name or `{db, coll}`. `whenMatched`: `"merge"` (default), `"replace"`, `"keepExisting"`, `"fail"`, or a pipeline that can read `$$new`. `whenNotMatched`: `"insert"` (default), `"discard"`, `"fail"`. An `on` other than `_id` needs a unique index on those fields; without one the error is 51183, `Cannot find index to verify that join fields will be unique`. |
| `$out` | Replaces the target collection with the pipeline's output. |
| `$densify` | Numeric fields, and date fields with a `range.unit` from `millisecond` to `year`. A date step is added to the previous value, as on `mongod`: a month step from 31 October gives 30 November, 30 December, 30 January, 28 February. |
| `$fill` | `{value: <expr>}`, `{method: "locf"}` and `{method: "linear"}`, with `partitionBy` / `partitionByFields` and `sortBy`. |
| `$setWindowFields` | `partitionBy`, `sortBy`, and `output` fields with a `documents` or `range` window. A range window over a date `sortBy` takes a `unit` from `millisecond` to `year`. |
| `$sample` | A random subset. See [Repeatable `$sample`](#repeatable-sample). |
| `$redact` | The expression must evaluate to `$$KEEP`, `$$PRUNE` or `$$DESCEND`; anything else is error 17053. |
| `$geoNear` | Needs a `2dsphere` or `2d` index, as on `mongod`; without one the error is 291, `unable to find index for $geoNear query`. See [Geospatial](geospatial.md). |
| `$collStats`, `$indexStats` | Real counts and sizes. |
| `$changeStream` | See [Change streams](change-streams.md). |

`$vectorSearch` finds the documents whose vectors are nearest a query vector,
in a [vector search index](indexes.md#vector-search-indexes). It is the first
stage of its pipeline, and later stages read each document's score with
`{$meta: "vectorSearchScore"}`. `$rankFusion` and `$scoreFusion` take it as an
input, beside a `$text` search or any other.

## `$group` accumulators

All of `mongod` 8.2's accumulators except `$accumulator` (JavaScript); the
[reference](mongodb-reference.md#group-accumulators) lists them.

`$median` and `$percentile` take `{input, method: "approximate"}`
(`$percentile` also takes `p: [<fractions>]`) and are computed with
`mongod`'s t-digest. `"approximate"` is the only method `mongod` 8.2 accepts;
any other gets error 2, `Currently only 'approximate' can be used as a
percentile 'method'.`

```python
orders.aggregate([{"$group": {
    "_id": None,
    "median": {"$median": {"input": "$total", "method": "approximate"}},
    "p90": {"$percentile": {"input": "$total", "p": [0.9], "method": "approximate"}},
}}])
```

`$sum`, `$avg`, `$min`, `$max`, `$stdDevPop`, `$stdDevSamp`, `$median` and
`$percentile` also work as expression operators outside `$group`, for example
`{$project: {total: {$sum: "$scores"}}}`.

## Expressions

`$expr` in a query, and computed fields in `$project`, `$addFields`, `$group`
and the other stages, use one expression language. The
[reference](mongodb-reference.md#expression-operators) lists every operator
and variable.

- **Types are BSON's.** `$type` reports the stored type: an `Int64` is
  `"long"`, an `int32` is `"int"`, a `Decimal128` is `"decimal"`.
- **Conversions check their range.** `$toInt` of a value outside int32 is
  error 241 (`ConversionFailure`) unless `$convert` is given an `onError`.
- **Time zones.** The date operators accept IANA names
  (`"Europe/Dublin"`) and UTC offsets (`"+05:30"`). An unknown name is error
  40485, `unrecognized time zone identifier`.
- **`$meta`.** `{$meta: "recordId"}`, `"indexKey"` and `"sortKey"` work in a
  `find` projection. In a pipeline they follow `mongod`'s rules for where
  document metadata is still available. `{$meta: "textScore"}` needs a `$text`
  in the pipeline's first `$match`, and is error 40218 without one.

An unknown operator is error 31325 (`Unknown expression <name>`) in a stage
and error 168 (`Unrecognized expression '<name>'`) in a query `$expr`.

## What is not supported

| Feature | Answer |
| --- | --- |
| `$function` | Error 31325, `Unknown expression $function` |
| `$accumulator`, `mapReduce` with JavaScript functions | Error 31264, `Cannot run server-side javascript without the javascript engine enabled` |
| `$where` | Error 6108304, `no globalScriptEngine in $where parsing` |
| `$search`, `$searchMeta` | Error 31082 (Atlas only) |
| An unknown stage | Error 40324, `Unrecognized pipeline stage name: '<name>'` |

There is no JavaScript engine in the server; the JavaScript answers are those
of `mongod --noscripting`.

## Repeatable `$sample`

`$sample` draws from fresh entropy on each call. To get the same sample on
every run, start the server with the environment variable
`SECANTUS_SAMPLE_SEED` set to an unsigned integer:

```bash
SECANTUS_SAMPLE_SEED=42 secantusd-mdb --port 27017 --storage-path ./data
```

## Pipeline tips

- Put `$match` first, so it is planned against the collection's indexes.
- Put `$match` before `$lookup` to shrink the outer side, and index the
  foreign field so each lookup is an index read.
- Use `explain` to see the plan:
  `db.command("explain", {"aggregate": "orders", "pipeline": pipeline, "cursor": {}})`.
  [Indexes](indexes.md#explain) describes the output.
