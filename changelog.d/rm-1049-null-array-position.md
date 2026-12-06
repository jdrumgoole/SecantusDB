### Rust MongoDB server: a null match needs the array position to exist

A query for null on a path through an array position, such as
`{"w.0": null}`, matched an array that has no element there (`{w: []}`),
and `{"w.0.y": null}` matched `{w: [5]}` or `{w: [null]}`. mongod 8.2.11
matches neither: an absent position, or a scalar reached by position, gives
no value at all rather than a missing one. `$eq`, `$in` with a null, `$ne`
and a `$lookup` on such a `foreignField` now answer as mongod does.

#### Fixed

- Fixes RM-1049 (tests/backlog/test_rm_lookup_local_array.py::test_a_null_match_on_an_array_position)
