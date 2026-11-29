### A decimal no double holds is written as mongod's KeyString

The KeyString encoder behind `dbCheck`'s `extraIndexKeysCheck` hashes and
the SBE `$lookup` joins now writes every finite `Decimal128` as mongod 8.2
does (`_appendNumberDecimal`): the truncated double with its decimal
continuation marker and bytes, the 2**53-2**63 integer form, and the tiny
and huge forms beyond the doubles. It used to refuse a decimal such as
`0.1`, so a `$lookup` over one fell back to a classic plan.

#### Fixed

- A `$lookup` whose keys hold an inexact decimal is explained as SBE's
  `IndexedLoopJoin`, as on mongod; `dbCheck` hashes such keys as mongod
  does (`tests/mongod_live/test_db_check_extra_index_keys.py`).

Fixes RM-838 (tests/backlog/test_rm_lookup_sbe.py::test_an_indexed_loop_join_over_inexact_decimal_keys_is_explained_as_sbe)
