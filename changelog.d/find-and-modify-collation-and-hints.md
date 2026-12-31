### findAndModify changes the document it returns, and hints read their index under any collation

On the Rust MongoDB server, a `findAndModify` under a collation that ignores
case or accents could return one document and change another. It happened when
two documents had string `_id`s the collation calls equal, such as `"k"` and
`"K"`: the command picked its document correctly, then wrote or removed the
first one whose `_id` compared equal. The write now goes to the document that
was picked. `update`, `delete` and `$merge` were checked against `mongod` 8.2.11
and did not have the fault. If you use `findAndModify` with a collation of
strength 1 or 2 and string `_id`s that differ only in case or accents, upgrade.

A query with both a `hint` and a collation now walks the index it names, where
it used to scan the collection. That also corrects `count`: under a collation
it ignored a hint to a sparse or partial index and counted documents the index
does not hold.

Hints are also matched the way `mongod` matches them. A key pattern written
with doubles, `{a: 1.0}`, names the index `{a: 1}`; it was refused. A key
pattern that two indexes share is refused, asking for the index by name; the
server used to pick one of them.

#### Fixed

- `findAndModify` under a collation updates or removes the document it
  returns (`tests/mongod_live/test_hinted_collated_reads.py`).
- A hinted read or write under a collation reads the hinted index, whichever
  collation the index has. Fixes RM-094
  (`crates/secantus-storage/tests/collated_routing.rs::a_hinted_index_is_walked_whatever_collation_either_has`).
- A hint's key pattern compares its directions as numbers, and one that names
  two indexes is `IndexNotFound` (27) with `mongod`'s message.
- `$in` on a hashed index returns documents in the index's order, not the
  list's.
- Creating a `2d` or `text` index with a collation, its own or the
  collection's, is refused (67) with `mongod`'s message. A `2d` index with one
  was created and the collation ignored.
- `explain` of an aggregate refused for its hint prints the collation in full,
  and a leading `$geoNear`'s refusal prints the collation it ran under.

#### Added

- Slow-query lines and profile entries carry `cacheInterruptibleMicros` and
  `cacheMandatoryMicros` beside `cacheMicros`. Fixes RM-364
  (`crates/secantus-commands/src/opdebug.rs::a_cache_wait_is_printed_with_its_two_kinds_as_the_engine_counted_them`).
