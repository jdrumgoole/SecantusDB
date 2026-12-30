### Compound indexes over fields of one array are keyed as mongod keys them

A compound index such as `{"items.sku": 1, "items.qty": 1}` held a key for
every `sku` combined with every `qty` of a document, where mongod holds one key
for each array element, and silently stopped at 10,000 keys. A document with
120 or more elements (25 with three fields) was missing from the index, so
`find`, `count`, `updateOne` and `deleteOne` matched nothing for its later
elements while `validate` reported the index valid; and a unique index refused
documents that mongod accepts.

#### Fixed

- Compound, multikey index keys are mongod's: fields that share an array expand
  together. No key is ever dropped. `multikeyPaths`, positional paths
  (`a.0.x`) and empty arrays follow mongod too.
- A query on two fields under one array no longer bounds both in the index
  scan, which left out documents whose two values are in different elements.
- A `2dsphere` compound index no longer keys extra nulls for elements that lack
  a field, and refuses a document that would need more than 100,000 keys (201),
  as mongod does.
- A compound wildcard index refuses an array in its other fields (7246301), as
  mongod does.

#### Changed

- **The store format is now 16** (17 in the release, which also changes the keys
  of SQL timestamps). A format-15 store without SQL tables is opened and its affected
  indexes are corrected, once, before it serves anything; this reads every
  document of the collections concerned, in batches, so the memory it takes
  does not grow with the collection. A crash part-way runs it again. After
  it, earlier builds (including released `secantusd-pg` binaries) refuse the
  store.
- A unique index of an older store can hold a duplicate that was never checked
  (past the 10,000th key, or between two sparse `(value, null)` keys). It is
  kept and reported in the server log.
