### An index-served `find` with a skip or a limit explains as SBE under `queryFramework: "sbe"`

Under a `queryFramework: "sbe"` query setting, an index-served `find` with
a `skip`, a `limit` or both now explains and runs as mongod 8.2.11's slot
program rather than in the classic shape. A skip with no filter over the
`FETCH` is planned under it, as a `limitskip none` over the index seek,
and a limit or a skip over a filtered `FETCH` sits above the `nlj`. The
run's statistics stop where mongod's do: the index seek is pulled only as
far as the limit asks, and the `isEOF` of a reopened `limit 1` or
interval `ixseek` stays set once an earlier opening reached it.

#### Fixed

- Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_indexed_find_is_mongods)
