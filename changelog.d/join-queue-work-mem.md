### A streamed join's rows wait for the client within `work_mem`

#### Fixed

- A select over a streamed join with no ORDER BY queued its joined rows
  for the client up to 16 MB of their estimated memory before writing the
  rest to disk, which with the allocator's slack rose a four-table
  select's RSS 64 to 72 MB on a busy CI runner, over RP-1227's 64 MB
  bound. The queue now holds what the session's `work_mem` allows (4 MB
  by default), as PostgreSQL's operators spill past it.
