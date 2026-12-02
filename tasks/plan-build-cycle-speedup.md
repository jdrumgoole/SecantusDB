# Plan: cut the per-item build cycle on the Mac lanes

Status: **done on the 12-core Mac** (2026-12-02, `origin/main` 7b2986f07,
cargo 1.100.0). Step 2 adopted with a 12 GB cap; steps 3 and 4 measured and
not adopted; an apparent debug-object leak turned out to be a counting error
(hard links), and `split-debuginfo` stays at its default. The numbers and
decisions are in "Mac results" below, and a ten-item MongoDB batch
confirmed it the same day ("First real batch"). The M1 takes the change as
it is.

Stop `scripts/fix_many.sh` wiping cargo's incremental state before every item,
then trim debug info on the big crates. On the Windows PC the wipe alone made
one item's compile work 428 s instead of 127 s.

## What the PC measured

Keeping incremental state cut one item's compile work from 427.8 s to 126.5 s.
The test was a one-line edit to `secantus-pgplan`, then the five compile passes
`gate_pg.sh --fast` runs, at the lanes' `CARGO_BUILD_JOBS=3`.

| Pass | Incremental kept (s) | Incremental wiped, as today (s) |
| --- | --- | --- |
| `secantus-pg` clippy | 10.8 | 57.4 |
| `secantus-pg` test build | 69.7 | 185.8 |
| `secantus-pg` build | 19.0 | 87.0 |
| workspace clippy | 8.0 | 25.8 |
| workspace test build | 19.0 | 71.8 |
| Total | 126.5 | 427.8 |

Three more PC numbers shape the later steps:

- Debug info: `line-tables-only` on four big crates took the `secantus-pg` test
  rebuild from 94-104 s to 39.5 s. The plain build did not change.
- Cold build: 86% of 2,549 CPU-seconds is third-party crates and build scripts
  that never change between fixes. Cold to gate-ready took 940 s at 16 jobs.
- Incremental state was 6.8 GB after one item.

All of this is one Windows machine (i7-11800H, NVMe, Defender on) at
`origin/main` 9c0bb1bd. Clippy with `-D warnings` fails on that machine's
toolchain, so the PC's two clippy rows were taken without `-D warnings`. Treat
all of it as a hypothesis for the Macs, not a result.

## Ground rules

Run this on the 12-core Mac, because its lanes are what the numbers have to
describe. The M1 gets the resulting change, not a second measurement.

- **Quiet machine.** No `fix_many.sh` batch and no other session building.
  Check `sysctl -n vm.loadavg` is under about 2 before each timed run.
- **Fresh picture.** `git fetch origin --prune` first. `origin/main` was
  db9c400d when this was committed.
- **Pinned worktree.** All timing happens in one detached worktree, and
  `git rev-parse HEAD` must read the same before and after:

  ```bash
  git worktree add --detach ../SecantusDB-measure "$(git rev-parse origin/main)"
  ```

- **No WiredTiger build needed there.** `rust_tasks._rust_env()` points cargo
  at the main checkout's WiredTiger build, which is how the PC run linked.
- **Files stay in the repo tree.** The script and its output go in the
  worktree's git-ignored `.scratch/`.
- **Long runs detached.** Start them through `scripts/detached_run.py`.
- **Budget.** The first build in the new worktree is cold: 10-15 minutes at 3
  jobs and roughly 30 GB of disk.
- **Teardown.** Remove `../SecantusDB-measure` when step 4 is done or skipped.

## Step 1 - Baseline on the Mac

Find out whether the wipe costs the Mac what it cost the PC, before changing
anything. About 40 minutes, mostly the cold build.

1. Save the script at the end of this file as `.scratch/measure_cycle.py` in
   the worktree.
2. Bring the worktree's targets up to date, then run the baseline:

   ```bash
   cd ../SecantusDB-measure
   PY="$(cd ../SecantusDB && pwd)/.venv/bin/python"
   $PY scripts/detached_run.py start --name warm -- $PY .scratch/measure_cycle.py warm
   $PY scripts/detached_run.py wait --name warm --timeout 3600
   $PY scripts/detached_run.py start --name baseline -- $PY .scratch/measure_cycle.py baseline
   $PY scripts/detached_run.py wait --name baseline --timeout 3600
   ```

3. Read `.scratch/measure.jsonl`. `baseline` writes four rounds: kept, wiped,
   kept, wiped. Compare the mean `total` of the two kept rounds with the two
   wiped rounds.
4. Copy the `step=rc (Ns)` summary lines from two or three recent lane gates
   into the results. They show how much of a 10-15 minute fast gate is compile
   at all, which the PC could not measure.

**Stop rule.** If wiped minus kept is under 60 s on the Mac, skip the change in
step 2. The bottleneck is then elsewhere, and the gate lines from item 4 say
where.

The script is syntax-checked and its edit placement was tested against `main`,
but it has not run on macOS. A failing pass stops the run and prints cargo's
error, because a failed pass ends early and its time is not a measurement.

## Step 2 - Keep incremental state

Replace the unconditional wipe in `scripts/fix_many.sh` with a size cap, and
size the cap from a growth test.

**Growth test.** Run six items with nothing wiped and read `incremental_gb`
after each round:

```bash
$PY scripts/detached_run.py start --name growth -- $PY .scratch/measure_cycle.py growth 6
```

- If the size levels off, set the cap to about 1.5 times the plateau.
- If it is still climbing by more than 1 GB a round at round six, set the cap
  to what the disk tolerates. A wipe every several items still beats a wipe
  every item.

The script's comment says cargo never removes stale incremental state. The
36 GB seen across two lanes on 2026-11-07 may instead be a plateau, and this
test says which. It is a lower bound either way: real items switch branches and
touch more crates than a two-file synthetic edit.

**The change.** In `lane()` (the `rm -rf` is near line 182), replace the
unconditional wipe with:

```bash
            # Incremental state is what makes the next item's rebuild cheap:
            # clearing it before every item cost <N> s of compile an item
            # (<machine>, <date>). Clear it only past a cap.
            local inc_gb
            inc_gb=$(du -sgc "$wt"/crates/target/*/incremental "$wt"/crates/*/target/*/incremental 2>/dev/null | awk 'END {print $1 + 0}')
            if [[ $inc_gb -gt ${SECANTUS_LANE_INCREMENTAL_MAX_GB:-20} ]]; then
                rm -rf "$wt"/crates/target/*/incremental "$wt"/crates/*/target/*/incremental
                echo "$(date '+%F %T') lane $k: ${inc_gb} GB of incremental state over SECANTUS_LANE_INCREMENTAL_MAX_GB (${SECANTUS_LANE_INCREMENTAL_MAX_GB:-20}): cleared" >>"$out/summary.txt"
            fi
```

The default of 20 is a placeholder for the number the growth test gives.
Rewrite the comment block above it too: it currently tells the reader to clear
before each item.

**The lane cap moves with it.** `SECANTUS_LANE_MAX_GB` (80) counts the whole
worktree, incremental state included. Keeping 20 GB of it means reaching 80
sooner and paying a cold build more often, so raise that default by the
incremental cap. The M1's smaller disk can set both lower through the
environment; the free-space floor is unchanged.

**Checks.** `bash -n scripts/fix_many.sh`, `./inv lint`, and
`tests/test_batch_scripts_exit.py`, the one test that references this script.

## Step 3 - Trim debug info

Measure `line-tables-only` on the Mac with `--config` flags, and write it into
the manifests only if the rebuild gets at least 15% faster.

Expect less than the PC's gain. macOS dev builds already default to
`split-debuginfo = "unpacked"`, which keeps debug info out of the link, and
linking is where Windows paid most.

**Measure.** Two variants, cheapest first, one at a time (`wait` on the first
before starting the second):

```bash
$PY scripts/detached_run.py start --name dbg4 -- $PY .scratch/measure_cycle.py debug big4
$PY scripts/detached_run.py start --name dbgall -- $PY .scratch/measure_cycle.py debug all
```

- `big4` trims four of our crates and rebuilds only those. This is what the PC
  measured.
- `all` trims the whole dev profile and rebuilds every dependency once, so it
  costs a cold build. Run it only if `big4` helps or disk growth is the goal:
  `secantus-pg` builds its dependencies at `opt-level = 2` with full debug
  info.

Compare `pg-test-build` and `total` in the two `debug-*-kept` rounds with the
`kept` rounds from step 1. Ignore `target_gb` here: a `--config` build adds a
second set of artifacts beside the first, so these rounds cannot show the disk
saving. Read that from lane growth per item after landing, against today's
roughly 4 GB an item.

**What it costs.** A debugger no longer shows local variables in the trimmed
crates. Panic messages and backtraces keep file and line.

**The change, if adopted.** Every excluded crate is its own workspace root with
its own profile, so the setting goes in each manifest whose target a gate
builds.

- `crates/secantus-pg/Cargo.toml`: add the line to the existing
  `secantus-core`, `secantus-storage` and `secantus-pgplan` override tables,
  and add a `[profile.dev.package.secantus-pg]` table.
- `crates/Cargo.toml`, which has no profile section today:

  ```toml
  [profile.dev.package.secantus-pgplan]
  debug = "line-tables-only"

  [profile.dev.package.secantus-core]
  debug = "line-tables-only"
  ```

- If `all` is the winner, use one `[profile.dev]` table with
  `debug = "line-tables-only"` in each of those two manifests instead.
- The MongoDB-side roots that `gate_rm.py` builds (`secantus-storage`,
  `secantus-storage-adapter`, `secantusdb`) are not measured by this plan.
  Leave them for a follow-up unless the PostgreSQL result is large.

Update the measured-times table in `crates/secantus-pg/Cargo.toml` with the Mac
numbers. The profile change makes every lane rebuild the affected crates once.

## Step 4 - sccache trial (optional)

A compiler cache should remove most of a cold build, which a lane pays after
every lane-cap wipe and in every new worktree. Do this only if cold builds
still hurt after steps 2 and 3. Nothing here has been run on any machine yet.

**Install.** `brew install sccache`. It is a new tool on the machine, so that
is Joe's call.

**Trial**, in the measurement worktree:

```bash
export RUSTC_WRAPPER=sccache SCCACHE_CACHE_SIZE=40G
sccache --zero-stats
rm -rf crates/target crates/secantus-pg/target
$PY .scratch/measure_cycle.py warm     # cold build, fills the cache
rm -rf crates/target crates/secantus-pg/target
$PY .scratch/measure_cycle.py warm     # cold build, should be mostly hits
sccache --show-stats
```

Adopt it if the second cold build takes under half the first.

**What to look for in the stats.**

- Third-party Rust crates should hit. They were 74% of cold CPU on the PC.
- Our own crates will not hit. Cargo compiles them incrementally and sccache
  does not cache incremental compiles. Step 2 covers them.
- The vendored C and C++ (ICU, libpg_query, snappy, zstd; 11% of cold CPU) hit
  only if the build scripts' compiler calls go through sccache. If the stats
  show no C or C++ hits, retry with `CC="sccache cc" CXX="sccache c++"`.
- This trial is the best case, because a wiped worktree keeps its paths. A
  different worktree may miss on anything compiled by absolute path, most
  likely the vendored C. Check that separately before promising it for new
  worktrees.

**The change, if adopted.** Near the top of `scripts/fix_many.sh`, so a machine
without sccache is unaffected:

```bash
command -v sccache >/dev/null && export RUSTC_WRAPPER=sccache
```

Sharing one cache between the two Macs needs a network cache backend, which is
a separate piece of work. The PC cannot share with them at all: it builds for a
different target.

## Landing and rollout

One branch and one PR carry whatever steps 2 to 4 adopted.

1. Claim it first. After `git fetch origin --prune`, check no branch or open PR
   already holds this, then create `lane-keep-incremental` in its own worktree
   off `origin/main` and push it before the first commit.
2. Make the changes there, not in the measurement worktree.
3. Add one fragment, `changelog.d/lane-keep-incremental.md`, with the Mac
   numbers. No version bump.
4. Run the checks from step 2. If a manifest changed, also run
   `scripts/gate_pg.sh --fast`, since the profile change touches every
   PostgreSQL build.
5. Open the PR, wait for green CI, merge, then remove the branch, its worktree
   and `../SecantusDB-measure`.
6. Pull `main` in the main checkout on both Macs before the next batch.
   `fix_many.sh` runs from there, and the existing lane worktrees are reused as
   they are.
7. Search `CLAUDE.md` and `.claude/skills/` for the per-item wipe and reconcile
   what they say. Delete this file, or mark it done with the Mac numbers.

**Confirm it in a real batch.** Over the first ten items, compare the
`pgserver-test`, `workspace` and `pgbuild` step times with the gate lines
collected in step 1. In `summary.txt`, count how often incremental state is
cleared and how often the cargo targets are wiped. Watch free disk on the M1.

**Not in this plan.** Making the Windows PC a third lane. It would add
throughput, not per-task speed, and it needs WSL: native Windows fails the
gate's clippy on lints the Macs do not report.

## Results to record

Fill the Mac column as each step finishes. Each row decides one step.

| Measurement | Decides | PC | Mac |
| --- | --- | --- | --- |
| Five passes, incremental kept (s) | Step 2 | 126.5 | 49.6 |
| Five passes, incremental wiped (s) | Step 2 | 427.8 | 172.2 |
| Incremental state after 1 item (GB) | Step 2 cap | 6.8 | 5.1 (8.4 just after a cold build) |
| Incremental state after 6 items (GB) | Step 2 cap | not measured | 5.1 |
| `pg-test-build`, full debug info (s) | Step 3 | 94-104 | 16.7 |
| `pg-test-build`, `big4` trimmed (s) | Step 3 | 39.5 | 16.1 |
| Cold build, no cache (s) | Step 4 | 940 at 16 jobs | 328 at 10 jobs |
| Cold build, sccache warm (s) | Step 4 | not measured | 223 at 10 jobs |
| Fast gate, compile steps as a share of the whole | What to do next | not measured | not separable, see below |

The last row matters most. If compile is a small share of a fast gate on the
Mac, the next target is test execution and load-waiting, not the compiler.

## Mac results (2026-12-02)

12-core Mac, pinned detached worktree at 7b2986f07, `CARGO_BUILD_JOBS=3` for
every timed round (10 for cold builds, which are not the measurement), load
under 2-2.5 before each run. Both rounds of each kind agreed within 2.5 s.

**Step 1 / 2: adopted.** Kept 49.6 s, wiped 172.2 s (pg-clippy 8.6 / 27.0,
pg-test-build 16.7 / 63.3, ws-clippy 5.9 / 13.5, ws-test-build 10.6 / 31.3,
pg-build 7.9 / 37.3): 123 s an item, past the 60 s stop rule. Six growth
rounds with nothing wiped held incremental state at 5.1 GB; it reads 8.4 GB
just after a cold build, before cargo drops the stale sessions. (These are
summed file sizes, which count a hard-linked file once per name; the lane
script's `du` counts it once and reads lower, so the cap fires late, not
early.) The cap is
12 GB, above that peak; the lane cap goes from 80 to 92.

**Step 3: not adopted.** `big4` `line-tables-only` took the five passes to
47.3 s, 4.6% faster, under the 15% bar (as expected: `unpacked` already keeps
debug info out of the link on macOS). `all` was not run.

**Step 4: not adopted** (sccache uninstalled, Joe). A cold build through an
empty cache took 358 s, through a full one 223 s (99.9% hits: Rust 1,031 of
1,033, C/C++ 1,596 of 1,597), short of the halving bar. What is left is our
own crates (incremental, which sccache does not cache), 270 uncacheable
build-script and link calls, and linking. Same-worktree hits only; at 3 jobs
it was not measured.

**Gate share.** This Mac's lanes run `gate_rm.py` (MongoDB), not
`gate_pg.sh`, and lane 2 gates on GitHub Actions. The newest local fast gate
on record (`gatepar3`, 2026-11-28) spent 593 s in build-only steps
(`binary-build` 173, `server-build` 420) and 792 s in cargo test steps that
mix compiling and running, but its steps overlap, so a wall-clock share
cannot be read from it.

**Not in the plan: an apparent debug-object leak, which was not one.** The
script's `target_gb` (summed file sizes) grew ~1.5 GB a round while
incremental state stayed flat, and a file listing across one item found
3,865 new `*.rcgu.o` files (1.86 GB by size), none removed, in
`target/debug/build/<crate>/<hash>/out/`: 256 per unit per build under new
names, which macOS's default `split-debuginfo = "unpacked"` keeps because
the binary's debug map points at them. But those names are hard links to
objects the incremental state already holds. Measured with `du`, which
counts an inode once, the targets did not grow at all: `unpacked` 15.64 ->
15.64 -> 15.64 GiB over two items, `off` 30.43 -> 30.36 -> 30.36. So
**do not size anything from summed file sizes in a cargo target**: they
over-count by the hard links (27.8 GB of incremental state by size was 9 GB
by `du`).

The `split-debuginfo` trial still stands as timing: `packed` 221 s for the
five passes (`dsymutil` on every link), `off` 49.9 s against `unpacked`'s
49.6. `off` drops file and line from backtrace frames (a panic still reports
its location) and lldb's source stepping. With no disk to gain, Joe kept the
default (2026-12-02).

What does grow a real lane (~4 GB an item, 43 GB after ~8 items on
2026-11-08) is not reproduced by a one-line edit repeated in place: it comes
from what real items do -- branch switches, more crates touched -- and is
still open. Measure it with `du`, per item, over the first ten items of the
next batch.

## First real batch (2026-12-02)

Ten MongoDB items (`fix_many.sh -j 2 -i rm-batch`, load ceiling 7,
`CARGO_BUILD_JOBS=3`) from `origin/main` c55fab4bd, with the per-item size
line from PR #3458. All ten landed, none declined, 10:05 to 13:53 (3 h 48 min).
Item wall times: lane 1 (local gate) 54, 33, 86, 35 min; lane 2 (Actions
gate) 27, 26, 73, 30, 27, 36 min.

**Disk, by `du`, at the start of each item:**

| lane | lane GB | incremental GB |
| --- | --- | --- |
| 1 | 20, 27, 27, 28 | 5, 7, 7, 7 |
| 2 | 39, 41, 41, 42, 42, 42 | 11, 12, 12, 12, 12, 12 |

After the first item a lane grows about 1 GB an item at most, and mostly not
at all. The ~4 GB an item of 2026-11-08 is not there. Incremental state was
never cleared and no cargo target was wiped in the ten items. Lane 2 sits at
the 12 GB cap (`du -g` rounds up, and the clear fires only above 12), so
expect it to clear once early in a batch and rebuild for about 2 minutes.

**Local gate steps, lane 1**, against `gatepar3` (2026-11-28). These are
from the item sessions' transcripts; three of the four items recorded them
(RM-1070, RM-973 in full; RM-1009 skipped the server build):

| step | `gatepar3` (s) | this batch (s) |
| --- | --- | --- |
| `binary-build` | 173 | 1, 1, 1 |
| `server-build` | 420 | 324, 326 |
| `rust-test` | 304 | 105, 39, 31 |
| `adapter-test` | 488 | 287, 270, 264 |
| `storage-engine` | 445 | 247, 258 |
| `ci-selected` | 266 | 190, 172 |
| `mongod-live` | 634 | 569, 565, 576 |

Not a clean A/B: `gatepar3` ran at load 5-11 beside a second local gate,
while this batch's other lane gated on Actions and lane 1's steps started at
load 2-5. `mongod-live` and `storage-engine`, which compile little, also
dropped 10-45%, so part of every gain is load. `binary-build` and `rust-test`
fell by far more than that, which is what keeping incremental state is for.
`mongod-live` (~570 s) is now the longest step in the fast gate, and it is
test execution, not compiling: that is the next target.

## The timing script

Save as `.scratch/measure_cycle.py` in the measurement worktree.

```python
#!/usr/bin/env python3
"""Time the compile half of `gate_pg.sh --fast` after a one-line edit.

Run from the root of the pinned worktree, with the main checkout's venv:

    PY=../SecantusDB/.venv/bin/python
    $PY .scratch/measure_cycle.py warm         # bring every target up to date
    $PY .scratch/measure_cycle.py baseline     # kept, wiped, kept, wiped
    $PY .scratch/measure_cycle.py growth 6     # six items, nothing wiped
    $PY .scratch/measure_cycle.py debug big4   # line-tables-only, four crates
    $PY .scratch/measure_cycle.py debug all    # line-tables-only, whole profile

Each round appends one JSON line to .scratch/measure.jsonl. A pass that fails
stops the run: a failed pass ends early, so its time is not a measurement.
"""

import glob
import json
import os
import pathlib
import shutil
import subprocess
import sys
import time

ROOT = pathlib.Path.cwd()
sys.path.insert(0, str(ROOT))
import rust_tasks  # noqa: E402  (the worktree's own copy)

ENV = {**os.environ, **rust_tasks._rust_env()}
ENV.setdefault("CARGO_BUILD_JOBS", "3")
PG = ROOT / "crates/secantus-pg"
WS = ROOT / "crates"
EDITS = [ROOT / "crates/secantus-pgplan/src/lib.rs", ROOT / "crates/secantus-pg/src/lib.rs"]
OUT = ROOT / ".scratch/measure.jsonl"
INCR = ["crates/target/*/incremental", "crates/*/target/*/incremental"]
TARGETS = ["crates/target", "crates/*/target"]
BIG4 = ["secantus-pg", "secantus-pgplan", "secantus-core", "secantus-storage"]


def git(*args: str) -> str:
    return subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True, check=True).stdout.strip()


def gb(patterns: list[str]) -> float:
    total = 0
    for pat in patterns:
        for d in glob.glob(str(ROOT / pat)):
            for base, _, files in os.walk(d):
                for f in files:
                    try:
                        total += os.lstat(os.path.join(base, f)).st_size
                    except OSError:
                        pass
    return round(total / 1e9, 1)


def debug_cfg(which: str) -> list[str]:
    if which == "all":
        return ["--config", 'profile.dev.debug="line-tables-only"']
    return [a for p in BIG4 for a in ("--config", f'profile.dev.package.{p}.debug="line-tables-only"')]


def passes(cfg: list[str]) -> list[tuple[str, pathlib.Path, list[str]]]:
    clippy = ["cargo", "clippy", "--all-targets", *cfg, "--", "-D", "warnings"]
    return [
        ("pg-clippy", PG, clippy),
        ("pg-test-build", PG, ["cargo", "test", "--no-run", *cfg]),
        ("ws-clippy", WS, clippy),
        ("ws-test-build", WS, ["cargo", "test", "--no-run", *cfg]),
        ("pg-build", PG, ["cargo", "build", *cfg]),
    ]


def edit(path: pathlib.Path) -> None:
    # Before the first top-level test module: clippy's items_after_test_module
    # rejects an item appended after one, and the gate runs with -D warnings.
    n = int(time.time())
    fn = f"#[allow(dead_code)]\nfn __measure_{n}() -> u64 {{\n    {n}\n}}\n\n"
    lines = path.read_text(encoding="utf-8").splitlines(keepends=True)
    at = next((i for i, line in enumerate(lines) if line.startswith("#[cfg(test)]")), len(lines))
    lines.insert(at, fn)
    path.write_text("".join(lines), encoding="utf-8")


def run_round(label: str, cfg: list[str], *, wipe: bool = False, edit_path: pathlib.Path | None = None) -> None:
    if edit_path is not None:
        edit(edit_path)
    if wipe:
        for pat in INCR:
            for d in glob.glob(str(ROOT / pat)):
                shutil.rmtree(d, ignore_errors=True)
    rec: dict = {
        "label": label,
        "head": git("rev-parse", "HEAD"),
        "jobs": ENV["CARGO_BUILD_JOBS"],
        "load1": round(os.getloadavg()[0], 1),
        "edited": edit_path.parent.parent.name if edit_path else None,
        "passes": {},
    }
    for name, cwd, argv in passes(cfg):
        start = time.monotonic()
        done = subprocess.run(argv, cwd=cwd, env=ENV, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        rec["passes"][name] = round(time.monotonic() - start, 1)
        if done.returncode:
            print(done.stderr[-3000:], file=sys.stderr)
            sys.exit(f"{label}: {name} failed (rc {done.returncode}); nothing recorded for this round")
    rec["total"] = round(sum(rec["passes"].values()), 1)
    rec["incremental_gb"] = gb(INCR)
    rec["target_gb"] = gb(TARGETS)
    OUT.parent.mkdir(exist_ok=True)
    with OUT.open("a") as fh:
        fh.write(json.dumps(rec) + "\n")
    print(json.dumps(rec), flush=True)


def main() -> None:
    mode = sys.argv[1] if len(sys.argv) > 1 else ""
    head = git("rev-parse", "HEAD")
    try:
        if mode == "warm":
            run_round("warm", [])
        elif mode == "baseline":
            for i in (1, 2):
                run_round(f"kept-{i}", [], edit_path=EDITS[0])
                run_round(f"wiped-{i}", [], wipe=True, edit_path=EDITS[0])
        elif mode == "growth":
            for i in range(1, int(sys.argv[2]) + 1):
                run_round(f"growth-{i}", [], edit_path=EDITS[i % len(EDITS)])
        elif mode == "debug":
            which = sys.argv[2]
            cfg = debug_cfg(which)
            run_round(f"debug-{which}-warm", cfg)
            for i in (1, 2):
                run_round(f"debug-{which}-kept-{i}", cfg, edit_path=EDITS[0])
        else:
            sys.exit(__doc__)
    finally:
        git("checkout", "--", *[str(p.relative_to(ROOT)) for p in EDITS])
    if git("rev-parse", "HEAD") != head:
        sys.exit("HEAD moved during the run: discard these numbers")


if __name__ == "__main__":
    main()
```
