### Rust MongoDB server: `top` lists the namespaces it has counted

`top` now lists each namespace it has a record of, as mongod's `Top` does,
rather than every collection in the catalog: a read of a collection that
does not exist is listed, and a collection whose record ended (a drop,
a rename, `convertToCapped`) is not, until it is used again.

#### Fixed

- Fixes RM-962 (tests/backlog/test_rm_040_split.py::test_top_lists_the_namespaces_it_has_counted)
- Filed RM-1082: the server's own reads (the oplog, sessions) are not counted, so `top` does not list them.
