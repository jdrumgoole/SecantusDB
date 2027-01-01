### `secantusd-mdb` reads a pipeline's stages in mongod's order, and runs `$listClusterCatalog`

MongoDB reads a pipeline twice. The first pass checks what the stages that
name other collections or read the server's state contain; the collation,
`let`, the namespace and where a stage may stand come after it, and the
contents of every other stage last. A pipeline with two mistakes is now
refused for the one MongoDB names.

`$listClusterCatalog` lists a database's collections and views, or every
database's when run on `admin`, with the `shards`, `tracked` and
`balancingConfiguration` options, its own privilege and its `explain`.

The same checks now cover the pipelines inside `$facet`, `$lookup` and
`$unionWith`, and a view's pipeline when the view is created or changed.
Several stages that read the server's state ran inside a `$facet`, where
MongoDB refuses them, and most mistakes in a view's definition surfaced only
when the view was read.

#### Added

- The `$listClusterCatalog` aggregation stage.
- `$planCacheStats` first in a `$lookup` or `$unionWith` pipeline.
- `$shardedDataDistribution` and `$listMqlEntities` are known stages, refused
  with MongoDB's own errors for a server that cannot run them.

#### Fixed

- The order in which an aggregation's mistakes are reported, for `$merge`,
  `$out`, `$lookup`, `$graphLookup`, `$unionWith`, `$facet`,
  `$changeStream`, `$collStats`, `$currentOp`, `$listSessions`,
  `$listLocalSessions`, `$rankFusion` and `$scoreFusion`.
- `{aggregate: 1}` is refused for its first stage only once every stage has
  parsed.
- `$graphLookup`'s refusals of a `from` that is empty or not a string,
  `$unionWith`'s of a `coll` that is not a string, and `$out.timeseries` in
  the refusals of `$out`'s time-series options.
- `create` and `collMod` refuse a view whose pipeline MongoDB refuses.
- `$indexStats`, `$collStats`, `$planCacheStats` and `$listCatalog` in a
  `$lookup` or `$unionWith` over a view read the collection beneath it, and
  are refused over a view with stages of its own or a time-series collection.
- `$unionWith` of a collection with an empty name is refused; it returned the
  other documents alone.
- `$collStats.operationStats` given a document is refused.
- `explain` refuses an `$out` or `$merge` into a system collection or an
  internal database, and `$merge` a target whose name begins with a dot
  whether or not there is anything to write.
