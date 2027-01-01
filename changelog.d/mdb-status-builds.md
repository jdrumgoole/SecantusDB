### `serverStatus` counts index builds, the profiler and compressed traffic

`serverStatus` on `secantusd-mdb` now has MongoDB's `indexBulkBuilder` and
`profiler` sections, and `network` separates what messages hold from what
they take on the wire.

`network.bytesIn` and `bytesOut` used to give a compressed message's size as
it was sent. As on MongoDB they now give its size before compression, and
`physicalBytesIn` and `physicalBytesOut` give the size on the wire. A client
that does not compress sees the same numbers in both.

#### Added

- `indexBulkBuilder`: indexes built over documents, the keys they sorted and
  those keys' bytes, and what a sort larger than
  `maxIndexBuildMemoryUsageMegabytes` wrote to disk. MongoDB compresses those
  files and this server does not, so `bytesSpilled` is larger here.
- `profiler`: entries written to `system.profile`, and operations whose entry
  could not be written.
- `network.physicalBytesIn` and `network.physicalBytesOut`.

#### Changed

- `network.bytesIn` and `network.bytesOut` count a compressed message at its
  uncompressed size.
- An index build that spills writes one temporary file for each index, where it
  wrote one for each sorted run, and spills at the same point as MongoDB.

#### Fixed

- `network.numRequests` and `bytesIn` no longer count a message whose body
  never arrived or could not be decompressed.
