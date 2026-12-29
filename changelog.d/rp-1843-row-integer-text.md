### A row comparison of `integer` with `'x' || 1` is an undefined operator

`row(1,2) = row(1, 'x'||1)` failed as an unsupported comparison when it ran;
PostgreSQL refuses it in parse analysis as 42883 "operator does not exist:
integer = text" at the operator. An untyped literal concatenated with a
typed non-array operand is now typed `text` (`textanycat` /
`anytextcat`), so the per-pair operator lookup refuses it.

#### Fixed

Fixes RP-1843 (tests/backlog/test_rp_found_rp1293.py::test_integer_equals_text_is_an_undefined_operator)
