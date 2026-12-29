### `$unwind` of a long array, and its options

`$unwind` copied the whole array once for each of its elements, so its time grew
with the square of the array's length. It now grows with the length.

#### Fixed

- An option of the wrong type is refused with `mongod`'s own error, and the
  first option at fault is the one named. The server said that the pipeline used
  a stage it does not support.
- A number in the path (`$a.0`) names a field, never a place in an array.
