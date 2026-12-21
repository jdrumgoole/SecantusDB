### The admin console: schema sampling and a geo plot

The console of `secantusd-mdb` (`--admin-port`) gains two pages for a
collection: slice 9 of `tasks/plan-rust-admin-ui.md`. Both are reads of
whoever is logged in to the console: on a server started with `--auth` a
user who may not read the collection sees the server's own refusal (status
403). Both do a bounded amount of work, and say on the page when a bound
was reached. Neither page runs any script, and the console still makes no
request to any other origin.

#### Added

- **Schema** (`/db/<db>/<collection>/schema`): a random sample of the
  collection (`$sample` of 100, 500 or 1,000 documents, read in batches of
  50 with a `maxTimeMS` of 30 seconds) and, for each field path in it, the
  share of the sampled documents that have it and the BSON types of its
  values with their counts. Types carry the names `$type` gives them, so
  `int`, `long`, `double` and `decimal` are four types. A path is shown as
  its steps, so the field `b` of `a` and a field named `a.b` are two rows,
  and the elements of an array are a step of their own (`[ ]`). The page
  walks at most 250,000 values of a sample, lists at most 500 distinct
  paths, enters documents and arrays at most 16 levels down and lists no
  path whose names are longer than 512 bytes together; when the value limit
  is reached the rest of the sample is not fetched and its cursor is
  killed.
- **Geo** (`/db/<db>/<collection>/geo`): for a collection with a
  `2dsphere` or `2d` index, a plot of the geometries a random sample holds
  at the indexed field (`$sample` of 100, 200, 500 or 1,000 documents,
  projected to that field). GeoJSON `Point`, `LineString`, `Polygon`, their
  `Multi` forms and `GeometryCollection` are drawn, and legacy coordinate
  pairs. The plot is an inline SVG the server writes: longitude across,
  latitude up, a plain grid, each shape titled with the `_id` of its
  document, and under it a table of the first 100 documents drawn, linked
  to their pages. It is a plot, not a map: there are no coastlines and no
  tiles, and nothing is fetched from anywhere. It holds at most 20,000
  vertices; a document that would pass that is counted and not drawn.

#### Changed

- A collection's page links its **Schema** and **Geo** pages, which were
  shown disabled until now.

#### Fixed

Found by these pages and fixed in the server:

- **`$sample` accepted a `size` of zero**, and of 0.5 or NaN, answering an
  empty batch, and refused a Decimal128 as not a number. The size is read as
  mongod 8.2.11 reads it (a whole number, truncated; a decimal rounded) and
  must be more than zero: code 28747, "size argument to $sample must be a
  positive integer" (`tests/mongod_live/test_sample_size.py`, 19 sizes).
