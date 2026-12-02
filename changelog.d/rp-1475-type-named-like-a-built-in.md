### A user type named like a built-in in another case is its own type

The Rust PostgreSQL server took an enum `"Date"` for the built-in `date`.
A quoted name keeps its case in the catalog's type key, and the lookup
of built-in types folded that key back to lower case. Every built-in's
name is lower case, so a key with a capital letter in it now always means
a user type, in a cast, a column, a PL/pgSQL parameter or variable, and
a function's result. Text a user writes for a type, as in
`to_regtype('Date')`, still folds, as it does in PostgreSQL.

Three nearby gaps found while fixing it are closed too. A SQL function
body that names a parameter of a quoted type no longer folds that type.
An enum's input error now names the type the way PostgreSQL prints it.
A PL/pgSQL `DECLARE` of an unqualified user type now looks the name up
through the search path.

#### Fixed

- `secantus-pgplan` `pgtypes::oid_of_name`: a type key with a capital
  letter in it is never a built-in. Raw type text goes through the new
  `oid_of_type_text`, which folds as the grammar does (`text_type_oid`).
- `secantus-pg` `sql_fn_params`: a SQL function's named-parameter
  reference is bound as `$n::<type>` with the type spelled as SQL
  (`plpgsql_fn::sql_type`), so `"Foo"` stays `"Foo"`. Before, `x "Foo"`
  was 42704 `type "foo" does not exist`.
- The enum input error (`invalid input value for enum ...`) prints the
  type as `format_type_be` does: quoted, and qualified when it is not
  visible (`"Foo"`, `low."E E"`).
- PL/pgSQL: a `DECLARE` of a bare user type is resolved through the
  temporary schema and the search path, as `TypenameGetTypid` does, both
  when CREATE checks it and when the variable gets its type. Before, it
  was 42704 off `public`, or `public`'s type when another schema came
  first.

Fixes RP-1475 (tests/backlog/test_rp_found_rp1233.py::test_a_type_named_like_a_built_in, tests/backlog/test_rp_found_rp1475.py::test_a_type_named_like_a_built_in_in_sql)
Fixes RP-1798 (tests/backlog/test_rp_found_rp1475.py::test_a_sql_function_parameter_of_a_quoted_type)
Fixes RP-1799 (tests/backlog/test_rp_found_rp1475.py::test_an_enum_input_error_quotes_its_name)
Fixes RP-1800 (tests/backlog/test_rp_found_rp1475.py::test_a_declared_type_is_found_on_the_search_path)
