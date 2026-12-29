### `ADD COLUMN ... NOT NULL` judges a computed column by its values

#### Fixed

- **A `GENERATED ALWAYS AS (...) STORED NOT NULL` column can be added to a
  table that has rows.** It was refused with `23502` before any value was
  computed.
- **A `NOT NULL` column whose `DEFAULT` expression comes out null is refused**
  (`23502`) when the table has rows. The column was added, with nulls in it.
