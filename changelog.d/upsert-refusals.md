### A refused upsert answers as mongod's does

The Rust MongoDB server read an upsert's statement before it made the
collection. mongod 8.2.11 makes the collection first, so a statement it
refuses leaves an empty collection behind and a hint is judged against it.
This server now does the same (tests/mongod_live/test_upsert_refusals.py).

#### Fixed

- `findAndModify` with `upsert: true` and `$expr` in its query is refused
  (224) when a document matches too; it used to update the document.
- An invalid `sort` in `update` or `findAndModify` is refused (15975 or
  15974); it used to be ignored.
- An upsert with an unknown `hint` on a missing collection is refused; it
  used to insert.
- A refused upsert's error is the one mongod reports when a statement has
  several.
