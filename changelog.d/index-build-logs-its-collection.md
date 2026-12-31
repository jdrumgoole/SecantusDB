### A collection an index build creates is logged like any other

Building an index on a collection that did not exist created the collection without an oplog entry or a timestamp. When the name had been dropped since the last checkpoint and the process was then killed, the store went back to before the drop but kept the new collection beside the old one. The next open took that for a store another server had written: it adopted the old collection again, and a replica-set member could refuse to open at all.

Only programs calling the storage library directly could reach this. The MongoDB server's `createIndexes` creates the collection first, with its entry.

#### Fixed

- `secantus-storage`: `create_index`, `set_collection_options`, `coll_mod` and `collection_uuid` log a `create` entry when they create the collection, and commit at its timestamp.
- `secantus-storage`: the first open after a kill no longer counts the whole store again because an index was loaded into a collection made since the last checkpoint.
