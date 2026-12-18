### `array_agg`, `string_agg`, `json_agg` and `jsonb_agg` over a join hold what PostgreSQL's states hold

The last aggregates that kept every input value, decoded, now keep what
PostgreSQL 15's transition functions keep. The expression over an aggregate
reads its value where it lies, without copying it. Over the 194,950 rows of a
join, measured as the server's peak working-set rise on Windows:

| query | before | after |
| --- | --- | --- |
| `array_length(array_agg(e.a), 1)` | +110 MB | +45 MB |
| `(array_agg(e.a))[1]` | +86 MB | +45 MB |
| `string_agg(e.a::text, ',')` | +126 MB | +6 MB |
| `json_agg(e.a)` | +164 MB | +6 MB |
| `jsonb_agg(e.a)` | +164 MB | +16 MB |

#### Fixed

- **`array_agg` of a pass-by-value type** (`int2`, `int4`, `int8`, the floats,
  `bool`) keeps each value as its Datum beside a NULL flag, as
  `accumArrayResult`'s `ArrayBuildState` does. A value of another form turns
  the state back into the values themselves, in order.
- **`string_agg` of text** keeps the text made so far, the delimiter before
  every value but the first, as `string_agg_transfn` appends to its
  StringInfo. **`json_agg`** keeps the array's text, as `json_agg_transfn`
  does, and **`jsonb_agg`** its parsed elements. Before, each of them kept
  every value, and then a document of each as well.
- **The expressions over an aggregate's output** are evaluated once for each
  group, over the group's values moved into the row rather than copied
  (`apply_row_expr_in_place`). `array_length`, `array_upper`, `array_lower`,
  `cardinality`, `array_ndims` and `array_dims` borrow their array argument,
  and a subscript reads a row's array where it lies.

Fixes RP-1227:

- `tests/backlog/test_rp_join_memory.py::test_array_agg_over_a_join_holds_only_its_values`
- `::test_a_subscript_of_array_agg_over_a_join_holds_only_its_values`
- `::test_string_agg_over_a_join_holds_only_its_text`
- `::test_json_agg_over_a_join_holds_only_its_elements`, for both `json_agg` and `jsonb_agg`

The new tests also check the length and MD5 of each value against
PostgreSQL 15.20's. A probe of 53 aggregate queries over `VALUES` lists
(NULLs, empty input, DISTINCT, ORDER BY, FILTER, bpchar blanks, a NULL
delimiter, timestamps, NaN and -0, GROUP BY, and expressions beside the
aggregate they read) answers as PostgreSQL 15.20 does, oids included.

RP-1227's last bullet, the inputs a searched join was said to hold, did not
reproduce, so the item is closed:

| shape | rise |
| --- | --- |
| 400,000 rows of a full, right or inner join on a column key | 5 to 31 MB |
| a three-table chain whose lower join makes 400,000 rows | 9 to 11 MB |
| a full or right merge join on expression keys | 5 to 6 MB |

#### Found

- **RP-2129:** a join on an expression over two relations
  (`zs.a = (e.a + g2.a) % 1000`) is a Nested Loop's Join Filter. PostgreSQL
  hashes on it. In a debug build the query took 212 s.
- **RP-2130:** a merge join on expression keys compares every pair of rows:
  2,000 by 2,000 rows take 220 s in a debug build, where a merge on column
  keys takes 0.1 s. Its plan is PostgreSQL's.

Gap tests: `tests/backlog/test_rp_expression_join_keys.py`.
