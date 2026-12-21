### `array || NULL` of the element type appends a NULL element

`text[] || text` is PostgreSQL's `array_append`, so a NULL of the element type is appended as a NULL element; the Rust PostgreSQL server treated it as `array_cat` with a NULL array and returned the array unchanged.

#### Fixed

- `select array['v1'] || null::text` is `{v1,NULL}`, and `null::text || array[...]` prepends a NULL, as on PostgreSQL 15.20.

Fixes RP-1978 (tests/backlog/test_rp_nonnullable.py::test_an_array_appends_a_null_element)
