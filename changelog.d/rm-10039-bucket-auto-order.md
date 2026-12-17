### `$bucketAuto` fills its buckets in mongod's order

mongod sorts the documents by the `groupBy` value to find the buckets, but
then answers the accumulators whose result is an order by the documents'
places in the stage's input. `secantusd-mdb` answered them in key order, so
a bucket spanning more than one key came out rearranged. Measured on mongod
8.2.11 for Windows and for Linux x86_64, with and without a `granularity`.

#### Fixed

- `$push`, `$concatArrays`, `$first`, `$last`, `$firstN` and `$lastN` in a
  `$bucketAuto` follow the input's order, and their arguments are evaluated
  for every document of the bucket, so a bad one is an error even when its
  value would not be kept.
- `$mergeObjects` in a `$bucketAuto` keeps, for a field several documents
  set, the value mongod keeps, and refuses a non-object with mongod's code
  there, 8745900 (it was `$group`'s 40400).
- The other accumulators take documents with equal keys in the order
  mongod's sort leaves them, which is its C++ library's `std::sort` and not a
  stable one: `$topN` and `$bottomN` over tied sort keys, for one.
- Fixes RM-10039 (tests/backlog/test_rm_tie_order_by_build.py::test_bucket_auto_fills_a_bucket_in_input_order).
- `$topN` and `$bottomN` work in the `output` of a `$bucket` and a
  `$bucketAuto`, and in a `$group` or `$setWindowFields` nested in a
  `$facet`, `$lookup` or `$unionWith` pipeline, which refused them as
  unrecognized expressions (168). An accumulator whose spec is not an object
  is refused there with mongod's code for an accumulator.
  Fixes RM-10046 (tests/backlog/test_rm_tie_order_by_build.py::test_a_bucket_output_takes_top_n).
- `$firstN`, `$lastN`, `$minN` and `$maxN` with no `input` as window
  functions are refused by name (5787907) rather than as unsupported.
  Fixes RM-10047 (tests/backlog/test_rm_tie_order_by_build.py::test_a_window_function_without_its_input_is_named).
