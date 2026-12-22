### A join's ON and its USING columns are analysed

The Rust PostgreSQL server now refuses a join condition PostgreSQL refuses,
where it used to run the statement and return the outer side's rows.

#### Fixed

- `JOIN ... ON <non-boolean>` is 42804 `argument of JOIN/ON must be type
  boolean, not type integer`; a NATURAL or USING column pair of different
  type categories is 42804 `JOIN/USING types integer and text cannot be
  matched`; and an ON or WHERE reference to a column a FROM subquery does
  not output (`s.nosuch`, or a name its alias list replaced) is 42703
  `column s.nosuch does not exist`, each as PostgreSQL 15.20 answers.

Fixes RP-1687 (tests/backlog/test_rp_found_rp1106.py::test_a_joins_condition_is_analysed)
