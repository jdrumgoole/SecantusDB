### Pipelines larger than memory finish

On the Rust MongoDB server, a `$sort` or `$group` over more data than the
process may hold now runs as `mongod` runs it: a stage pulls a few documents at
a time from the one ahead of it, and a blocking stage keeps to its budget
(100 MB by default) and spills the rest to disk. The spill files were written
before, but the whole input was read and decoded ahead of the first stage, so a
pipeline over several times the server's memory failed with 146, or ended the
process.

It holds behind `$match`, `$project`, `$set` and `$unwind`, in a view, in the
sub-pipelines of `$lookup` and `$unionWith`, and across `getMore`s. Inputs under
16 MB run as they did.

#### Fixed

- `aggregate`: `$sort`, `$group`, `$sortByCount` and `$count` over an input past
  16 MB stream it (`tests/mongod_live/test_large_pipelines.py`).
- `$lookup` queries a collection too large to hold for each outer document, and
  runs a sub-pipeline that reads nothing of the outer document once.
- A `$sort` that leads a `$lookup`'s or `$unionWith`'s sub-pipeline sorts whole
  documents, as its query's plan does: without `allowDiskUse` it is refused
  (292) where `mongod` refuses it, whatever a `$project` behind it drops.
- That refusal carries the planner's prefix while the sub-pipeline's plan is on
  trial, as on `mongod` 8.2.11.
- The pipeline of a `$unionWith` keeps to the memory limits set with
  `setParameter`, and in a `getMore` to `allowDiskUse: false`.
- A limited sort that spills returns documents with equal keys in `mongod`'s
  order.
- `$bucket` and `$switch` with no matching branch answer 7158303 from the
  slot-based engine and 40066 from the classic one, as `mongod` 8.2.11 does.
- `explain` counts every document of a pipeline whose results pass 16 MB.
- Spill files go to `<dbpath>/_tmp`, which a start empties, as `mongod`'s do. A
  killed server used to leave them in the system's temporary directory for good
  (`tests/test_rust_binary_crash_durability.py`).
- A cursor batch is held once while its reply is built, not three times.
- One `$map`, `$filter`, `$reduce`, `$concatArrays`, `$concat` or `$range` that
  outgrows a server's memory limit is refused (`ExceededMemoryLimit`, 146). It
  ended the process.
