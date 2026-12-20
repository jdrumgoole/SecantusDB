### A PL/pgSQL block's DDL error names its statement as the internal query

An analysis error raised by a DDL statement inside a PL/pgSQL body
(`do $$ begin create table t2 (x nosuchtype); end $$`) now carries the
statement as its internal query and the position in it, as PostgreSQL's
`_SPI_error_callback` reports it, instead of a bare CONTEXT frame.

#### Fixed

- Fixes RP-1648 (tests/backlog/test_rp_found_rp1361.py::test_plpgsql_ddl_error_internal_query)
