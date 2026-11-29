### A `$lookup` over decimal keys a double holds is explained as SBE

The KeyString encoder now writes a `Decimal128` that a double holds exactly
(`NumberDecimal("4")`, `NumberDecimal("1.5")`) as that double, as mongod
8.2.11 does, so an indexed loop join over such keys is explained as an
`IndexedLoopJoin` instead of a classic `$cursor` and `$lookup`.

#### Fixed

- Part of RM-838 (tests/backlog/test_rm_lookup_sbe.py::test_an_indexed_loop_join_over_decimal_keys_is_explained_as_sbe); a decimal no double holds exactly stays open under RM-838.
