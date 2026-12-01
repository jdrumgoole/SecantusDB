### Rust PostgreSQL server: the `record_image` operators compare anonymous record fields

`*=`, `*<>`, `*<`, `*<=`, `*>` and `*>=` refused any record holding an
anonymous record, such as `row((1,2))`. Two such fields of the same row type
now compare by the tuple PostgreSQL builds, and fields of different row types
are never equal. The field names are part of the row type: a `ROW(...)` names
its fields `f1`, `f2`, and a subquery's row uses its column names. Two cases
are still refused with `0A000`: an ordering between two different row types,
and a row type with a field that can carry a type modifier or a collation
(`text`, `varchar`, `numeric` and others).

#### Fixed

- A `record_image` comparison over an anonymous record field, or an array of
  them, is answered. Fixes part of RP-976
  (tests/backlog/test_rp_found_rp590.py::test_record_image_over_anonymous_record_fields).
