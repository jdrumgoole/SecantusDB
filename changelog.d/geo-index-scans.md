### Geo indexes are read as mongod reads them

The code that lays out geo index keys, chooses which cells a query reads and walks outwards for `$near` was written again
from recorded answers, and compared with a running mongod 8.2.11 on thousands of random queries: the same documents in the same
order, with the same distances and the same `explain` counts.

#### Fixed

- `2d` indexes: a document with several points is returned once, at the place mongod returns it.
- `$ne` on a field of a geo index beside a region returns the same documents as without the index.
- `explain` lists the filters of geo scans, and the counters of each `$near` ring, as mongod does.
- Checking a stored polygon of tens of thousands of points takes a fraction of a second wherever it lies; one drawn round the
  point 0, 0 took time with the square of its points.
