### Agent cloud: a database wakes in half the time and takes a fifth of the memory

From a client's first packet to its first correct answer, a sleeping database
now does about half the work it did, and an awake one that nobody is using holds
12 MB for PostgreSQL and 8 MB for MongoDB, where it held over 50.

#### Changed

- A worker takes no 2 MB pages, and does not write a large block of memory to
  make it zero.
- MongoDB's spill engine is opened by the first operation that spills, or the
  first `serverStatus`, in the cloud's workers: `secantus_mdb::Builder::spill_at_start`.
  The servers people run themselves open it as they start, as before.
- `secantusd-pg` opens a store that was closed cleanly without rebuilding its
  B-tree pages from the rows, looking for what killed sessions left, or reading
  its statistics from text. After a crash it still does all of it.
- `secantusd-mdb` and `secantusd-pg` compare the storage catalogue with their
  registry as they open a store only if it was not closed cleanly by the same
  version.
- Three changes to the bundled WiredTiger, of speed and memory only: opening a
  table reads its configuration once, a zstd context is made when one is first
  wanted, and eviction threads that are told to end no longer spin until each
  one's own flag is cleared.
