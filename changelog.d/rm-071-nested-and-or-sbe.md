### An aggregate behind nested `$and` / `$or` explains and runs in SBE

The Rust MongoDB server now builds mongod 8.2.11's slot-based filter for a
`$match` whose `$or` holds an `$and` (or whose `$and` holds an `$or`), at any
depth: each nested group prints as its own parenthesised `&&`s or `||`s,
with the lambdas numbered over the whole tree, as mongod prints them. An
`$in` anywhere in the tree reads its values from the command.

#### Changed

- RM-071 in part (tests/mongod_live/test_sbe_filtered_front_explain.py).
