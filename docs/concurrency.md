# Concurrency: what scales, what doesn't

`secantusd-mdb` is a single-node server: one process and one WiredTiger
store. This page is about what that means for **concurrent writers**, many
client connections issuing inserts, updates and deletes at the same time.

The short version, measured 2026-11-18 with `secantusd-mdb` and `mongod` each
running as a one-member replica set whose default writes wait for the
journal: the server's write path scales monotonically, 1.5× at two writers,
2.1× at four and 2.6× at eight (10.2k docs/s), and has no cliff. `mongod`
8.0.38 scales further, to 3.4× (19.7k docs/s). It starts 1.5× ahead with one
writer and is 1.9× ahead at eight. If your workload depends on write
throughput that keeps climbing past eight writers, run `mongod`.

:::{note}
**Not comparable to figures published before 2026-08-22.** The sweep used to
share one store across every writer count, so each row measured a different
database — with 8 KiB documents the eight-writer row wrote into a tree holding
everything the earlier rows left behind. That biased scaling *downwards*, and
on a smaller disk it eventually exhausted space outright and took WiredTiger's
ENOSPC panic mid-sweep.

Each row now gets a fresh store. Every engine improved as a result, most at
high writer counts where the accumulation was worst — including `mongod`, which
is unchanged code and gained 14% at eight writers.

**Measured on a dedicated cloud instance (8 vCPU) against mongod 8.0.29**, as
part of cutting `secantusdb-v0.5.3-beta.163` — so these are the figures for the
build you can actually download. Absolute throughput is lower than the earlier
workstation-measured numbers because the cores are slower; the **scaling
ratios**, which is what this page reports, are if anything better. `mongod` is
the control: it scales 5.15× here against 4.65× on that workstation, which
confirms eight writers on eight vCPUs is not core-starved.
:::

## What scales fine

- **Concurrent reads.** Multiple `find` / `count` / `aggregate` calls
  against the same or different collections run in parallel under
  WiredTiger's MVCC. Reads don't block writes and don't block other
  reads.
- **Per-connection isolation.** Each TCP connection gets its own server
  thread, and reads on one connection do not wait for reads on another.
- **Single-writer throughput.** A single connection driving batched
  `insert_many` of 8 KiB documents sustains ~12,687 docs/s (fully durable,
  journaled, on an 8-vCPU cloud instance; 2026-08-26 baseline).

## What doesn't scale

Aggregate write throughput *without bound*. The server reaches a
WiredTiger ceiling as writers are added: its scaling flattens between four
and eight writers (2.1× → 2.6×, still monotonic). A pure-C program writing
straight to WiredTiger (the `wt_poc` case below) tops out earlier, around
two to four writers, and regresses past its peak.

The benchmark and its data are in `bench/wt_poc/`; you can re-run it on
your hardware to confirm.

### The headline number

`bench/wt_poc/` holds a C program that calls `libwiredtiger` directly from
pthreads, with no server above it: 50,000 row inserts of about 1 KiB each,
split across N writers, each writing to its own table.

| N writers | Pure C + pthreads |
|---|---|
| 1 | 276,449 rows/s (1.00×) |
| 2 | 340,106 rows/s (1.23×) |
| 4 | 352,731 rows/s (1.28×) |
| 8 | 285,146 rows/s (1.03×) |

This is the best case for this workload: nothing but WiredTiger on the
write path. It reaches about 1.3× its single-thread throughput and then
flattens and regresses.

The bottleneck is at the WT C library level — B-tree page locks, log
write serialisation, cache eviction, internal scheduler. It's the
same library `mongod` uses, but `mongod` gets multi-writer scaling by
running a careful C++ scheduler above WT that takes advantage of
lower-level WT primitives (per-cursor concurrency hints, parallel
cursor batches, careful checkpoint coordination). SecantusDB does not
have that scheduler.

### End-to-end: `secantusd-mdb` and mongod

Measured with the concurrency harness (`bench/concurrency.py`), medians of
three interleaved runs: N writer processes, each streaming `insert_many`
batches of 100 through `pymongo` into its own collection, each server on an
on-disk WiredTiger store. The chart and table below are regenerated from
those measurements on every release (`invoke concurrency-refresh`); the
committed numbers are in `bench/results/concurrency.json`.

```{raw} html
<style>
.dviz-wrap { --dv-mongo:#2a78d6; --dv-rust:#eb6834; --dv-py:#0891b2;
  --dv-ink:#334155; --dv-ink2:#64748b; --dv-grid:#e2e8f0; --dv-ref:#94a3b8; margin:14px 0; }
@media (prefers-color-scheme: dark) { body:not([data-theme="light"]) .dviz-wrap {
  --dv-mongo:#3987e5; --dv-rust:#d95926; --dv-py:#0891b2;
  --dv-ink:#cbd5e1; --dv-ink2:#94a3b8; --dv-grid:#1e293b; --dv-ref:#475569; } }
body[data-theme="dark"] .dviz-wrap {
  --dv-mongo:#3987e5; --dv-rust:#d95926; --dv-py:#0891b2;
  --dv-ink:#cbd5e1; --dv-ink2:#94a3b8; --dv-grid:#1e293b; --dv-ref:#475569; }
.dviz { width:100%; height:auto; display:block; }
.dv-lab { font:500 12.5px/1 sans-serif; fill:var(--dv-ink); }
.dv-val { font:600 11.5px/1 sans-serif; fill:var(--dv-ink); }
.dv-tick { font:500 11px/1 sans-serif; fill:var(--dv-ink2); }
.dv-grid { stroke:var(--dv-grid); stroke-width:1; }
.dv-ref { stroke:var(--dv-ref); stroke-width:1.5; stroke-dasharray:4 3; }
.dv-x { font-size:0.82em; opacity:0.75; }
.dv-legend { display:flex; gap:16px; flex-wrap:wrap; margin:6px 0 4px; font-size:0.85rem; color:var(--dv-ink2); }
.dv-legend .chip { display:inline-block; width:12px; height:12px; border-radius:3px; margin-right:6px; vertical-align:-1px; }
</style>
<!-- concurrency-viz:begin -->
<div class="dviz-wrap"><div class="dv-legend"><span><span class="chip" style="background:var(--dv-mongo)"></span>mongod</span><span><span class="chip" style="background:var(--dv-rust)"></span>Rust server</span></div><svg viewBox="0 0 790 320" role="img" aria-label="Write throughput in documents per second as concurrent writers are added" class="dviz"><text x="48" y="12" text-anchor="end" class="dv-tick">docs/s</text><line x1="56" y1="270" x2="668" y2="270" class="dv-grid"/><text x="48" y="274" text-anchor="end" class="dv-tick">0</text><line x1="56" y1="212" x2="668" y2="212" class="dv-grid"/><text x="48" y="216" text-anchor="end" class="dv-tick">5k</text><line x1="56" y1="153" x2="668" y2="153" class="dv-grid"/><text x="48" y="157" text-anchor="end" class="dv-tick">10k</text><line x1="56" y1="94" x2="668" y2="94" class="dv-grid"/><text x="48" y="98" text-anchor="end" class="dv-tick">15k</text><line x1="56" y1="36" x2="668" y2="36" class="dv-grid"/><text x="48" y="40" text-anchor="end" class="dv-tick">20k</text><text x="56" y="290" text-anchor="middle" class="dv-tick">1</text><text x="143" y="290" text-anchor="middle" class="dv-tick">2</text><text x="318" y="290" text-anchor="middle" class="dv-tick">4</text><text x="668" y="290" text-anchor="middle" class="dv-tick">8</text><text x="362" y="310" text-anchor="middle" class="dv-lab">concurrent writers</text><path d="M56.0,201.2 L143.4,155.8 L318.3,90.0 L668.0,39.4" fill="none" stroke="var(--dv-mongo)" stroke-width="2"/><circle cx="56.0" cy="201.2" r="4.5" fill="var(--dv-mongo)"><title>mongod — 1 writer: 5,900 docs/s</title></circle><circle cx="143.4" cy="155.8" r="4.5" fill="var(--dv-mongo)"><title>mongod — 2 writers: 9,800 docs/s</title></circle><circle cx="318.3" cy="90.0" r="4.5" fill="var(--dv-mongo)"><title>mongod — 4 writers: 15,400 docs/s</title></circle><circle cx="668.0" cy="39.4" r="4.5" fill="var(--dv-mongo)"><title>mongod — 8 writers: 19,700 docs/s</title></circle><path d="M56.0,223.6 L143.4,198.8 L318.3,172.3 L668.0,150.7" fill="none" stroke="var(--dv-rust)" stroke-width="2"/><circle cx="56.0" cy="223.6" r="4.5" fill="var(--dv-rust)"><title>Rust server — 1 writer: 4,000 docs/s</title></circle><circle cx="143.4" cy="198.8" r="4.5" fill="var(--dv-rust)"><title>Rust server — 2 writers: 6,100 docs/s</title></circle><circle cx="318.3" cy="172.3" r="4.5" fill="var(--dv-rust)"><title>Rust server — 4 writers: 8,300 docs/s</title></circle><circle cx="668.0" cy="150.7" r="4.5" fill="var(--dv-rust)"><title>Rust server — 8 writers: 10,200 docs/s</title></circle><text x="674" y="43" class="dv-val" fill="var(--dv-mongo)">mongod 19.7k</text><text x="674" y="155" class="dv-val" fill="var(--dv-rust)">Rust 10.2k</text></svg></div>
<!-- concurrency-viz:end -->
```

<!-- concurrency-table:begin -->
| N writers | Rust server (docs/s) | mongod (docs/s) |
|---|---:|---:|
| 1 | 4,000 | 5,900 |
| 2 | 6,100 | 9,800 |
| 4 | 8,300 | 15,400 |
| 8 | 10,200 | 19,700 |
<!-- concurrency-table:end -->

(The chart is each server's aggregate write throughput in documents per
second.)

Two shapes, from one droplet run of three interleaved passes
(2026-11-18, DigitalOcean `s-8vcpu-16gb`, medians shown):

- **mongod scales furthest.** It reaches 1.7× at two writers, 2.6× at four
  and 3.4× at eight, relative to its own single-writer rate. That is the C++
  scheduler above WiredTiger doing its job.
- **The Rust server scales monotonically.** It reaches 1.5×, 2.1× and 2.6×,
  with no cliff in any pass. The earlier peak-then-collapse shape (2.6× at
  four, easing back to 1.6× at eight) was found by profiling and removed in
  two steps:
  - The opportunistic **oplog prune** had been taking ~36% of the sustained
    write path. Every sweep re-read the full value of every doomed row; it
    now scans keys only.
  - The oplog's 16-way shard split had outlived the append hotspot it was
    built for. It is one append-tuned table now, `local.oplog.rs` as in
    `mongod`.

  The flattening that remains between four and eight writers is
  **WiredTiger itself**: cache eviction and checkpoint pressure inside one
  WiredTiger connection, not a SecantusDB lock.

**Passes are noisy on a shared-CPU droplet.** At eight writers the three
passes gave 9.8k–14.6k docs/s for the Rust server and 16.2k–29.1k for
`mongod`, so read the shapes, not the last digit. Absolute rates depend on the
machine; compare them only within one run.

Until 2026-11-18 this chart compared against a *standalone* `mongod`, which
does not wait for the journal on a default write. Its figures (for example
41.5k docs/s for the Rust server and 127.7k for `mongod` at eight writers)
measured weaker durability on the `mongod` side and are not comparable with
these.

### mongod pays for an oplog too

The chart above now runs `mongod` as a single-node replica set. That mode
keeps an oplog, as SecantusDB always does because change streams need one.
This older measurement (workstation, 2026-10) shows what that choice costs
`mongod`. `bench/mongod_replset_ab.py` runs the
identical workload against a single-node replica set (medians of 3
interleaved reps):

| mongod configuration | 1 writer | 8 writers |
|---|---:|---:|
| standalone (no oplog) | 113.2k docs/s | 503k docs/s |
| replica set, explicit `w:1` | 84.0k docs/s | 305k docs/s |
| replica set, default write concern | 11.8k docs/s | 68.6k docs/s |

The oplog double-write costs mongod −26% (1 writer) / −39% (8 writers) —
the same structural cost SecantusDB pays. The bigger surprise is the
default-config row: since MongoDB 5.0 the implicit write concern is `w:majority`, and on
a one-node set a majority ack waits for a journal fsync — a ÷7 cliff that
dwarfs the oplog itself. So a single-node replica-set mongod *as people
actually run it for change streams* writes at 11.8k / 68.6k docs/s on
this hardware.

### Why disabling logging doesn't fix it

A natural follow-up: maybe the journal is the serialiser. The same C
benchmark was run with `log=(enabled=false)`:

| N writers | Pure-C + pthread, no log |
|---|---|
| 1 | 1,007,557 rows/s (1.00×) |
| 2 | 1,156,150 rows/s (1.15×) |
| 4 | 700,035 rows/s (**0.69×**) |
| 8 | 347,176 rows/s (**0.34×**) |

Single-thread is much faster (~4×) but multi-thread is *worse* —
collapses at N=4 and N=8. Disabling logging is a single-writer
optimisation that loses crash durability AND fails to deliver
concurrency.

### What this means for your workload

- **One connection doing batched writes** is the simplest fast
  configuration: `pymongo`'s `insert_many` in batches of 100.
- **Many connections doing concurrent writes** scale monotonically, to 2.6×
  the single-writer rate at eight writers in the run above, with no cliff
  and with every acknowledged write journaled. Run `mongod` if you need
  write throughput that keeps climbing steeply past a handful of writers.
- **Many connections doing concurrent reads** scales fine. Reads use
  MVCC snapshots and don't contend.
- **Mixed reads and writes** work as expected: reads run in parallel
  against an MVCC snapshot while writes proceed.

## Mitigations within SecantusDB

If you need more write throughput from one server, the levers are:

1. **Batch larger.** `insert_many` in batches of 100 is about twice the
   throughput of `insert_one`. Larger batches have diminishing returns.
2. **Reduce server-side work.** Drop indexes you do not need. Each index
   adds a key encoding and a WiredTiger write per document.
3. **Disable the oplog if you do not need change streams or point-in-time
   recovery.** Start `secantusd-mdb` with `SECANTUS_DISABLE_OPLOG=1` set.
   That halves the WiredTiger writes per document.
4. **`writeConcern: w: 0`** for fire-and-forget writes: the client does not
   wait for the server's acknowledgement. Throughput rises on the client
   side; the server's cost is unchanged, and the client does not learn of a
   failed write.
5. **A non-journaled oplog (opt-in, for measurement).**
   `secantusd-mdb --oplog-nonlogged` (or `[storage] oplog_nonlogged` in the
   configuration file, or `SECANTUS_OPLOG_NONLOGGED=1`) creates the oplog and
   pre-image tables without journaling. It applies when a store is first
   created. The oplog is then durable only as of the last checkpoint: a crash
   loses its tail, and with it change-stream resume and point-in-time
   recovery for that interval. **It is accepted only on a store whose data
   tables are journaled** (`--data-logged`). On the default store the data is
   recovered by replaying the oplog, so a non-journaled oplog would leave
   nothing in the journal; the server refuses that combination at open,
   naming `--data-logged`. It buys little (about 4% when measured).
6. **WiredTiger cache size.** A larger cache is the strongest single knob
   under sustained writes (+26% at eight writers in one sweep). The daemon's
   default is `mongod`'s: half of the memory after the first 1 GB, and at
   least 256 MB. A server embedded with `secantus_mdb::Server::builder()`
   defaults to 256 MB. `--cache-size` (or `cache_size`) overrides it; see
   [Configuration](configuration.md#sizing--cache_size).
   `SECANTUS_WT_CONFIG_EXTRA` appends raw WiredTiger connection
   configuration for experiments. Two cautions from the same sweep: log
   pre-allocation (`prealloc=true`) hurt at eight writers (−8%), and
   **never turn oplog block compression off**: throughput fell to about 19%
   of the ceiling, because larger uncompressed pages mean more eviction I/O,
   and I/O volume, not CPU, is the constraint.

An asynchronous oplog, written off the writer's path by a background thread,
once existed as a further option. It has been removed: the oplog follows
`mongod`'s model, each write's entry written in the write's own transaction,
and `--oplog-async` is no longer accepted.

The defaults already carry the measured winners: the oplog is one table
(`local.oplog.rs`, keyed by a RecordId from the entry's timestamp, as
`mongod`'s; sixteen shard tables once existed to spread an append hotspot
that the RecordId + prune work eliminated), and the oplog/preimage
btrees are created append-tuned (`split_pct=100,leaf_page_max=128KB`).
With those defaults a fully-durable eight-writer load sustains ~half
of the no-oplog ceiling (~96k docs/s of 8 KiB documents on the
reference box, vs ~43%/75k before the prune fix and these defaults).

The ceiling: with a journaled oplog the limit is WiredTiger's aggregate
write rate in one process. Past that, sustained multi-writer scaling means
running `mongod`, or running without the oplog.

The pure-C benchmark in `bench/wt_poc/` is kept in the repository as
reproducible evidence that the ceiling is WiredTiger's. Re-run it on your
hardware to confirm the numbers.

## Tracking

The concurrency chart above is regenerated by `invoke do-perf` and
`bench/concurrency_chart.py`; compare a new run with the one published
here to catch a scaling regression.
