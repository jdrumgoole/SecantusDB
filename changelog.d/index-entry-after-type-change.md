### Changing a number's type no longer takes a row out of its indexes

An update that changed the type or scale of an indexed number and not its
value (`1.0` to `1`, an int to a long, `0.0` to `-0.0`, a `numeric` from `1`
to `1.00`) removed the index entry of the document or row. The data stayed,
but a query that used the index no longer found it, and a unique index
accepted a second one with the same value. The entry now stays, with its new
type.

An index that has already lost entries is not repaired by upgrading. On the
MongoDB server, `validate` reports the missing entries; drop the index and
create it again. On the PostgreSQL server, drop and create the index
(`REINDEX` does not repair it). A unique index may first need the duplicates it
let in removed.

#### Fixed

- Index maintenance of an update in the storage engine both Rust servers use:
  an entry whose key stays the same is rewritten in place
  (`tests/mongod_live/test_index_after_type_change.py`,
  `test_an_update_to_an_equal_value_leaves_the_row_in_its_index`).
- A write made while a wildcard index is being built: an array that lost one of
  two equal values (`[1, 1.0]` to `[1.0]`) lost its entry
  (`a_type_change_during_a_build_keeps_the_entry`).
