### Rust MongoDB server: a long query costs in step with its length

A query can be long without being hard: an `$in` of 80,000 values, an `$or` of
50,000 branches, a pipeline of a thousand stages. Several of these took time
with the square or the cube of their length, up to minutes for one request.

#### Fixed

- A large `$in` or `$nin` read through an index looks each document up in a hash
  of the list instead of comparing it with every value, arrays included.
  `explain` with `executionStats` does the same.
- A wide `$or`, a pipeline of many `$match` stages behind others, a `$group` of
  many fields, a wide `partialFilterExpression`, and a transaction over many
  collections are planned without going back over what was already read.
- `dbCheck` on a collection with a collation reads it once, through its `_id`
  index, and not again for every batch.
- Views cannot carry a pipeline past 1,000 stages. A chain of views that holds
  more is refused with `mongod`'s 7749501, as is a `$lookup` or `$unionWith`
  whose pipeline passes the limit with its view's in front, and `explain`
  refuses what the command does.
- A `find` or `aggregate` that ran out of `maxTimeMS` with documents already in
  hand is answered with error 50. The connection was closed instead.
