### A `public` type is qualified when `public` is off the search path

The Rust PostgreSQL server names a `public` type as `public.h` in messages
when the search path does not reach `public`, as `format_type_be` does.

#### Fixed

- With `public` off the path, `drop function f(public.h)` reported
  `function f(h) does not exist`; it now names `f(public.h)`.
- A function's arguments in `pg_get_function_arguments` are printed once
  the statement's own domains, enums and composites are known, so a
  `public` domain on the path prints bare (`y d822`), not `public.d822`,
  on a new store.

Fixes RP-1929 (tests/backlog/test_rp_found_rp1396.py::test_public_type_off_the_path_prints_qualified)
