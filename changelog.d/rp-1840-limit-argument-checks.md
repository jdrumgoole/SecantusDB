### A LIMIT or OFFSET with a column or a text argument is refused as PostgreSQL refuses it

The Rust PostgreSQL server now applies `transformLimitClause`'s checks:
a LIMIT or OFFSET that references a column is 42P10 ("argument of LIMIT
must not contain variables") at the column, and one of type text is 42804
("argument of OFFSET must be type bigint, not type text") at the argument.
A bare string literal stays bigint's input, as before.

#### Fixed

- Fixes RP-1840 (tests/backlog/test_rp_found_rp1293.py::test_a_limit_with_a_variable_or_a_text_argument_is_refused)
