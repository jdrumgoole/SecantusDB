### A jsonpath literal's error points at the literal, and an unknown `like_regex` flag's reason is its DETAIL

`secantusd-pg` reports a jsonpath input error where PostgreSQL 15.20 does:
at the literal, whether it is cast (`'$ ?? x'::jsonpath`, `jsonpath '...'`,
`cast(... as jsonpath)`, an array of paths), passed to a `jsonb_path_*`
function (by position or as `path =>`) or the operand of `@?` / `@@`. A path
read as text first (`'...'::text::jsonpath`) still has no position, as there.

#### Fixed

- A jsonpath literal's input error had no position.
- `like_regex ... flag "z"` was 42601 with the reason folded into the
  message; the message is now "invalid input syntax for type jsonpath" and
  the reason its DETAIL, `Unrecognized flag character "z" in LIKE_REGEX
  predicate.`
- `like_regex ... flag "x"` was accepted; it is now 0A000 `XQuery "x" flag
  (expanded regular expressions) is not implemented`, as on PostgreSQL. With
  `q` beside it, `x` is ignored, as there.
- A `jsonb_path_*` function's or `@?` / `@@`'s jsonb argument that does not
  parse was refused with the value quoted in the message and no DETAIL; it
  is now `jsonb_in`'s error (`Token "x" is invalid.`, with its CONTEXT), at
  the literal. A json literal operand of another jsonb operator
  (`'{}'::jsonb @> 'x'`) is placed at the literal too.
- Fixes RP-1236 (`tests/backlog/test_rp_jsonpath_input_errors.py::test_jsonpath_input_error`,
  `test_jsonpath_argument_input_error`), RP-1811
  (`tests/backlog/test_rp_jsonpath_input_errors.py::test_xquery_x_flag_is_refused`)
  and RP-1812 (`tests/backlog/test_rp_jsonpath_input_errors.py::test_jsonb_argument_input_error`).
  Files RP-1808 (the jsonpath scanner's error text is not
  `jsonpath_yyerror`'s), RP-1809 (`jsonpath = unknown` is accepted) and
  RP-1810 (an untyped literal no row reaches is never read by its type's
  input function).
