### A long filter is planned and cached in step with its length

A filter of many clauses was sorted, compared and planned clause against clause, and the plan cache kept the whole filter once for every plan it had tried. An `$and` of 800 `$or`s over two indexed fields took over 5 seconds and 2 GB, and each new shape of it kept 150 MB for as long as the server ran. The same filter now takes under a second on a debug build and keeps next to nothing.

#### Fixed

- Sorting a filter's clauses, dropping repeated ones and reducing its boolean expression no longer compare every pair of clauses.
- A query is tried with at most 64 plans, as in `mongod` 8.2, and planning them checks `maxTimeMS`.
- Candidate plans share one copy of the filter instead of holding one each.
- `explain` lists the backup of a blocking plan second, as `mongod` does.

#### Added

- `internalQueryCacheMaxSizeBytesBeforeStripDebugInfo`: past this size of all plan caches (0.5 GB), a new entry leaves out `createdFromQuery`, `cachedPlan`, `creationExecStats` and `candidatePlanScores` in `$planCacheStats`.
- `internalQueryCacheMaxEntriesPerCollection`: how many plans are cached for one collection (5,000).
