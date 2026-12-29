# Hard resets under load: `secantusd-mdb` 0.5.3-beta.201 (RM-004)

One DigitalOcean `c-16` in `lon1` (Xeon Platinum 8280, Linux 6.8.0-155, ext4),
2026-12-29, the released Linux binary, `bench/hard_reset/run.py`. 64 writers
insert, update, delete and commit two-collection transactions, each asking for
`w: 1, j: false`, until the machine is reset under them.

| reset | `--sync-on-commit` | seconds of writes | acknowledged | lost |
| --- | --- | ---: | ---: | ---: |
| `sysrq` | yes | 2 | 19,894 | 0 |
| `sysrq` | no | 6 | 75,072 | 856 |
| `sysrq` | yes | 8 | 62,698 | 0 |
| `power_cycle` | yes | 6 | 65,014 | 0 |
| `sysrq` | yes | 75 | 540,357 | 0 |
| `power_cycle` | no | 6 | 105,513 | 513 |
| `sysrq` | yes | 12 | 95,158 | 0 |
| `power_cycle` | yes | 20 | 170,251 | 0 |
| `sysrq` | no | 9 | 110,233 | 532 |
| `sysrq` | yes | 5 | 42,056 | 0 |
| `power_cycle` | yes | 3 | 41,704 | 0 |
| `sysrq` | yes | 15 | 109,824 | 0 |

With `--sync-on-commit`, nine resets lost none of 1,146,956 acknowledged
writes. Without it all three lost some, as `w: 1, j: false` allows: the
resets do discard what was not synced. In all twelve no transaction was
half there, the index agreed with its collection, `validate` with `full: true`
found nothing, and the server took writes again.

What this does not show: a disk that loses data it has said it flushed. A
reset of the virtual machine leaves the host's storage running.

## What the sync costs

Inserts a second, the median of three 4 s trials, and in brackets the writes
that shared one disk flush. The clients ran on the same machine. The disk did
20,869 `fdatasync` calls a second. mongod is 8.2.11, a one-member set.

| | 1 client | 8 clients | 64 clients |
| --- | ---: | ---: | ---: |
| `secantusd-mdb --sync-on-commit` | 1,552 (0.5) | 5,818 (0.9) | 6,383 (1.8) |
| `secantusd-mdb` | 2,833 (124.5) | 13,168 (675.3) | 11,504 (589.9) |
| `secantusd-mdb, j: true` | 1,696 (0.9) | 7,142 (1.2) | 8,244 (2.8) |
| `mongod, j: true` | 1,054 (0.9) | 6,224 (3.8) | 14,012 (5.4) |
| `mongod, j: false` | 4,732 (211.9) | 19,987 (999.4) | 14,932 (765.8) |

A lone writer under `--sync-on-commit` pays two flushes an insert: the
commit's own, and the commit that moves `oplogTruncateAfterPoint` before the
reply (RM-736). `j: true` pays one for both. At 64 clients mongod with
`j: true` shares each flush among about twice as many writes as this server.
