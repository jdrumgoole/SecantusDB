### Backlog lanes log their size at every item

`scripts/fix_many.sh` now writes one line per item to the batch summary with
the lane worktree's size and its incremental-state size, both from `du`, so a
batch shows how fast a real lane grows and which part grows. A one-line edit
repeated in place grew nothing, while real lanes have grown about 4 GB an
item; these lines are how the difference gets pinned down.

#### Changed

- `scripts/fix_many.sh`: an `item <n> starts at <x> GB, <y> GB incremental`
  line per item in `.scratch/fix_many/summary.txt`.
