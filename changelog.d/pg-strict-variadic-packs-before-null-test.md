### A STRICT VARIADIC function runs when a packed argument is NULL

The Rust PostgreSQL server tested a STRICT function's arguments for NULL
before it packed a VARIADIC call's trailing arguments into their array. So
`uvar(null, 'x')` over `uvar(variadic text[]) strict` was NULL, where
PostgreSQL 15.20 runs the function on `{NULL,x}` and answers 2. A WHERE on
such a call, over the nullable side of a LEFT join, lost the NULL-extended
rows. The arguments are now packed first, as PostgreSQL's parser packs them
into an `ArrayExpr`, and only a NULL fixed argument or an explicit
`VARIADIC NULL` skips the call.

#### Fixed

- `secantus-pgplan` (`correlated::call_user_function`): a user function call
  takes the call's own `VARIADIC` (`FuncCall.func_variadic`) instead of
  guessing it from whether the last value is an array, packs the trailing
  arguments, and only then applies the STRICT NULL test.
  `uvar(variadic array['a', null])` is 2, `uvar2(1, null)` over
  `uvar2(int, variadic text[])` is 1, and `select * from uvar(null, 'x')` is 2.

Fixes RP-1427 (tests/backlog/test_rp_nonnullable.py::test_strict_variadic_packs_before_the_null_test)
