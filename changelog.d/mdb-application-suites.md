### MongoDB server: projections, `$concatArrays`, `$pop` and `$pull` as mongod 8.2 answers them

Found by running mongomock's unchanged test suite against mongod 8.2.11 and
then against this server.

#### Fixed

- `$elemMatch` in a find projection does not say whether the projection
  includes or excludes: beside `b: 0` the rest of the document stays. Where
  the projection includes, the matched array comes after the fields kept.
- `$slice` beside a computed field keeps only its own field, and beside
  `_id: 1` the sliced fields keep the document's order.
- `$concatArrays` takes one operand written without a list.
- `$pop`, `$pull` and `$pullAll` of a path that runs through a scalar are
  refused with code 28 (`Cannot use the part (x) of (a.x) to traverse the
  element ({a: 1})`) instead of changing nothing.
