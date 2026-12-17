### A write of many through a multikey or geo index keeps what it wrote when its time runs out

An `updateMany` or `deleteMany` under `maxTimeMS` writes the documents its plan has returned before the budget ends, as mongod 8.2.11 does. Through an `$in` of arrays, an `$elemMatch` or a geo region, this server wrote nothing: before the statement's first write its planner read every document of the collection to learn the multikey paths of the index, where mongod reads the paths its catalog keeps. The write now starts at once, and those reads reach the index a page at a time.

#### Fixed

- The planner no longer scans the collection for the multikey paths of an index whose catalog row records them, nor of an index on one `2d` or `2dsphere` field; the scan stays for a row that predates the record (RM-390, `tests/backlog/test_rm_found_2026_11_10_rm390.py`).
- A write of many through an `$in` / `$eq` of a null, document, array or regex, an object-form `$elemMatch` or a `$geoWithin` region over a `2d` or `2dsphere` index reads its candidates between mongod's bounds, a page at a time, writing each page first. `test_a_paged_write_through_the_remaining_shapes_touches_what_mongod_touches` holds that it reaches every document the whole read did.
- Still open under RM-390: a `deleteMany` of an ordinary collection in a replica set through a geo region or an `$in` of regexes reads every match first.
