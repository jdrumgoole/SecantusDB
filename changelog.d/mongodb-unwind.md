### `$unwind` of a long array, its index and its options

`$unwind` copied the whole array once for each of its elements, so an array of
40,000 took minutes. It now takes time with the array's length.

#### Fixed

- `includeArrayIndex` writes a `long`, as `mongod` does; it wrote an `int`.
- A dotted `includeArrayIndex` sets a nested field. It wrote a field whose name
  had a dot in it.
- A path that is not a field path (`$a..b`, `$$ROOT`, `$a.`) is refused with
  `mongod`'s error; it unwound nothing and said so to nobody. Options of the
  wrong type give `mongod`'s own errors.
- A number in the path (`$a.0`) names a field, never a place in an array.
