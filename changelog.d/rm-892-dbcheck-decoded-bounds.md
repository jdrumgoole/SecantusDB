### Rust MongoDB server: `dbCheck` hashes index keys between decoded bounds

`extraIndexKeysCheck` reads each batch's keys twice. mongod makes the second
read's bounds from the batch's decoded keys, which are not always the keys
the first read found: a `Decimal128` between 2**53 and 2**55 with a fraction
can decode as another number. The batch's MD5 then covers other keys, or
none. This server used the keys themselves as the bounds.

#### Fixed

- The hash read of an `extraIndexKeysCheck` batch starts and ends at the
  batch's decoded keys written again as KeyStrings, as in mongod 8.2.11, so
  its MD5 matches when a decimal key decodes as another number.
  Fixes RM-892 (tests/backlog/test_rm_db_check_decimal_batch.py::test_a_fraction_past_two_to_the_53_hashes_as_mongod).
