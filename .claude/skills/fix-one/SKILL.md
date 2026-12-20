---
name: fix-one
description: Take ONE item from a named SecantusDB backlog, fix it, commit it and merge it into main, end to end. Fires on "/fix-one", "fix one", "fix one item from the <x> backlog", "pick a backlog item and resolve it". Arguments are the backlog -- `postgres` / `pg` / `rp` (tasks/backlog-rust-postgres.md), `mongodb` / `mongo` / `rm` (tasks/backlog-rust-mongodb.md), or a backlog file name -- and optionally an item ID (`RP-296`) or a choice rule ("hardest", "smallest", "oldest"). Sequences the backlog, batch-worktree and ci-check protocols; holds the order of steps and the stop conditions, not their detail.
---

# Fix one backlog item, from claim to merged main

To start from a clean context, run it in a new session:
`scripts/fix_one.sh postgres [ID|rule]` (add `-p` for headless). A skill
cannot run `/clear` itself. Several items: `scripts/fix_many.sh postgres
<count>` runs fix_one sessions in two lanes.

**Headless (`-p`) sessions end when your turn ends.** Never end a turn
while a background build, gate, CI wait or agent of yours is still
running: the work dies with the session (2026-11-01: a run ended mid-gate
and left its fix uncommitted). Wait for each result before you stop, and
commit as soon as the fix exists so nothing is lost.

**The other way round: a background task you leave running holds the
session open.** `fix_one.sh` runs `claude -p` with
`CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=0`, so after your report the session
waits for every background task of yours to end, however long. Wait on a
gate with one `scripts/detached_run.py wait --name <run>`, which ends when
the run does. Never wait with an `until grep ... <log>` loop: once your
teardown deletes the log, the loop runs to its timeout (RM-997,
2026-12-03: a 50-minute loop on a deleted `.detached-runs` log held its
lane 36 minutes after the report). Before the report, stop (`TaskStop`)
every background task of yours still running. **Schedule no wakeup
(`ScheduleWakeup`)**: the background `detached_run.py wait` already
brings you back when the gate ends, and a pending wakeup holds the session
open until it fires (RM-972, 2026-12-05: a 20-minute fallback held its
lane 13 minutes after the report).

**Integration mode: `into <branch>` in the arguments** (`/fix-one postgres
into pg-batch`; `scripts/fix_many.sh -i pg-batch` passes it). The fix lands
on that integration branch instead of `main`, after the local gate and with
no CI wait: CI runs once on the integration branch's PR to `main`, which the
batch's orchestrator lands in snapshots with `scripts/land_batch.sh` (Joe, 2026-11-06: a session spent
~40 of its 35-60 min waiting on CI). Where a step below says `origin/main`,
read `origin/<branch>`; step 7 has the landing. Never push to `main`.

**Lane mode: `lane <path>` in the arguments** (fix_many passes it with
`-i`). Work in that existing worktree instead of creating one: it is the
lane's, reused item after item so its cargo target and venv stay warm
(step 2 has the switch, step 8 what to leave). Never remove it.

**Bundle mode: `bundle RP-a,RP-b,...` in the arguments** (with `into` and
`lane`, from a driver that hands one lane a bundle at a time). The items
share one mechanism, and working them in one session keeps what the first
one taught you for the rest (Joe, 2026-11-13: bigger items are bundled "so
we don't lose context"). It changes these steps:

- **Read every item in the bundle, and reproduce each, before writing
  code** (steps 1-3). Plan the order: the item whose change the others
  build on first. Skip an ID already gone from `origin/<branch>`.
- **Claim once**, a branch named for the bundle (`bundle-<first ID>`).
- **One commit per item**, each closing or trimming its own item, with its
  own `changelog.d/` fragment and its own gap test re-marked (step 5). A
  commit may close only part of an item (trim it, `backlog` "Working an
  item" step 5).
- **Gate and push as you go**: `gate_pg.sh --fast` after each item (or
  each two small ones), then rebase and push to `<branch>` (step 7). Never
  hold a gated commit unpushed while you start the next item: a session
  that ends mid-bundle loses whatever is not on origin.
- **Stop when the next item needs more than the context you have left**,
  or the bundle is done. Leave every remaining item's text accurate: what
  you learned about it goes into its prose, so the next session starts
  from it.
- **Report** `landed on <branch> at <sha>` with the LAST sha you pushed,
  and one more line, plain text: `bundle left: RP-x RP-y` (the items still
  open) or `bundle left: none`.

One item (or one bundle), one branch, one PR, one merge, one teardown. Every step below
points at the skill that owns its detail -- read that skill when you reach
the step, do not work from memory.

## 0. Resolve the backlog

| argument | file | IDs |
| --- | --- | --- |
| `postgres`, `pg`, `rp`, `rust-postgres` | `tasks/backlog-rust-postgres.md` | `RP-nnn` |
| `mongodb`, `mongo`, `rm`, `rust-mongodb` | `tasks/backlog-rust-mongodb.md` | `RM-nnn` |
| a file name under `tasks/backlog-*.md` | that file | its prefix |

**Refuse the Python backlogs** (`backlog-python-*.md`): they are a record,
not worked (CLAUDE.md). No argument: ask which backlog, one question.

This session now works ONE Rust server: the one this backlog belongs to
(CLAUDE.md). Load `rust-pg-server` for RP, `rust-mongodb-explain` when an RM
item touches the planner or explain.

## 1. Pick the item

- **PG backlog: check `main`'s psycopg Windows gauge first.** No PR or
  push runs it (Joe, 2026-11-25: no Windows build for debug builds), so
  the weekly run is where a regression shows:
  `gh run list --workflow psycopg-windows.yml --branch main --event schedule --limit 1 --json conclusion,headSha,url`.
  If it is `failure`, that regression is the item: reproduce it, fix it,
  file it if it is not one PR.
- An ID was given: take it.
- Otherwise list the open items (`grep -n '^- \[ \] \*\*' <file>`), read
  the candidates, and pick by the rule given (default: the most
  consequential wrong answer that fits one PR). Skip items marked
  `**Decision needed`** (they are Joe's) and `Verify: none --` items whose
  remainder no test can check. Say which item and why in one line.

## 2. Claim it (`batch-worktree`, CLAUDE.md "Claim a backlog item")

```bash
git fetch -q
git ls-remote --heads origin | grep -i <id>      # someone else's claim?
gh pr list --state open                          # an open PR for it?
git log origin/main --oneline -S'<ID>' | head    # closed already?
# integration mode: also `git log origin/<branch> -S'<ID>'`, and base on it
git worktree add ../SecantusDB-<slug> -b <slug> origin/main
cd ../SecantusDB-<slug> && git push -u origin <slug>   # the claim
```

**Lane mode** replaces the `worktree add` line:

```bash
cd <lane path>
git status --short                     # must be clean (ignored files aside)
git fetch -q origin && git switch -C <slug> origin/<branch>
git -c protocol.file.allow=always submodule update --init vendor/wiredtiger
git push -u origin <slug>              # the claim
```

The `-c protocol.file.allow=always` is needed on Joe's Mac: its checkout
points the submodule at a local path, which git refuses by default
(`transport 'file' not allowed`), so `./inv sync` then fails.

If the lane is not clean, a previous item left work behind: save it with
`git diff HEAD > .scratch/lane-leftover-<date>.diff`, say so in your report,
then `git reset --hard && git clean -fd` (never `-x`: that deletes the warm
target and venv).

Claimed elsewhere: pick another item, never share or touch their branch.

## 3. Reproduce before building (`backlog`, `differential-probe`)

Build from the worktree (`./inv rust-pgserver-build` / `./inv
rust-binary-build`, `CARGO_BUILD_JOBS=3`), provision its venv with `./inv
sync` (needs the submodule update above first), then
run the item's `Verify:` tests. In a lane worktree both are incremental
and take a minute or two; still run both, as the branch moved.

```bash
.venv/bin/python -m pytest -o addopts= -m "backlog or backlog_fixed" <verify test>
```

- `FIXED?` (it passes): confirm with a probe, then close it (step 5) with
  no code change.
- `BROKEN`: repair the gap test first. It asserts the real product's
  answer, so never weaken it.
- Size it from what the probe shows. If the fix turns out to be a
  decision (a stand-in mechanism, a generated artifact, a changed default),
  stop and ask Joe as `backlog` "Decisions" says, faithful option first.

## 4. Fix it

- **Find the code through the graphify graph before reading files
  broadly** (CLAUDE.md "Tooling"). The main checkout's graph covers
  `origin/main` as of the session that last refreshed it; query it from
  your worktree or lane:

  ```bash
  # the main checkout's graph, from any worktree, on any machine
  g="$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/graphify-out/graph.json"
  graphify query "where is <behaviour> decided" --budget 1500 --graph "$g"
  graphify explain "<symbol>" --graph "$g"
  graphify path "<caller>" "<callee>" --graph "$g"
  ```

  Grep is better for a literal string: the item's error message, a
  SQLSTATE, a function name. Do not run `graphify update` from a session:
  `start-session` refreshes the one graph in the main checkout, and a lane
  would write a second 160 MB copy. Code your branch changed is not in the
  graph yet, so read that code itself.
- Build the most faithful version of the real product's behaviour
  (CLAUDE.md design constraints).
- **A fix that changes an answer the server gives (an error code, a
  message, a position, a row) can break an older test that pinned the
  wrong answer.** Grep `tests/` for the old answer and the statement that
  produced it, and run every test that matches:

  ```bash
  grep -rln '<old SQLSTATE or message>\|<the statement>' tests/
  .venv/bin/python -m pytest -o addopts= -n0 <file>::<test> ...
  ```

  In integration mode this is the only local check of those tests:
  `--fast` skips `pg-suites`, where most of them live, and runs only the
  backlog files the change touched, so include `tests/backlog/` in the
  grep and run what it finds. On 2026-11-11
  RP-485's 3F000 fix passed its fast gate and turned snapshot PR #2676
  red, because a slice test still expected "undefined function". When a
  matching test asserts the old answer, probe the real product. If the
  fix is right, change that test to the product's answer in the same
  commit and say so in the report. Never loosen it to accept both answers.
- Shared storage crates are allowed. Say in the PR that the other server
  links the change, and verify that server's backlog too (step 6).
- Add a regression test beside the code where one fits (a crate test, a
  `tests/` file), as well as the gap test.
- **The backlog is frozen** (`tasks/plan-final.md` rules 1-2, Joe,
  2026-12-19): **anything you find is fixed in this branch before it
  lands, with a plain regression test and no ID.** Filing is refused
  (`tools/backlog.py ids` exits 1; `tests/test_backlog_markers.py` fails
  on a new ID). A fix that must happen on another platform or the other
  server is a hand-off line in section 6 of the plan, nothing else. If a
  find is too big for this PR, stop and say so in the report rather than
  landing the item with the find open. The paragraph below is the
  pre-freeze rule, kept for its history.
- **(Before the freeze) Anything else you find: fix it here when it is small, file it when it
  is not** (Joe, 2026-11-28; `backlog`, "Found while working"). Small
  means in the code this fix already touches or beside it, no design
  question, and about 30 minutes or less. A small find gets a reserved ID (add it to
  the backlog file without an ID line, run `tools/backlog.py ids`, then
  delete its lines again) and a gap test marked `backlog_fixed` in the
  same commit, and the changelog fragment names it (`Fixes RP-nnn
  (<test>)`) beside the item's own line. A larger find is filed with its
  gap test and left open, as before. In batch 4 (2026-11-26..28) fixes
  filed 65 items while closing 37; most finds were small and had their
  gap test written already.

## 5. Close the item in the same change (`backlog`, "Working an item")

- Gap test marker `backlog("ID")` -> `backlog_fixed("ID")`, docstring in
  the past tense.
- Delete the item's lines from the backlog file by an anchored span, then
  read the removed lines: `git diff tasks/ | grep '^-'`.
- `changelog.d/<slug>.md`: headline, lede, `#### Fixed`, and the line
  `Fixes <ID> (<test path>::<test>)`. No version bump, no
  `docs/changelog.md` edit.

## 6. Gate, once, at the end

**PG backlog: run `scripts/gate_pg.sh`** (`--storage` if you touched the
shared storage crates) through `scripts/detached_run.py`, and wait for it.
It runs every step below that a PG change can reach -- the PG crate and
the clean workspace, a rebuild, the suites CI's pg-oracle lane runs, the
login comparisons, the backlog verify with `--regressions`, lint and ruff
-- writes each step's exit code to `.scratch/gate/<step>.rc`, and ends
with `gate=0|1`. It replaces `rust-gate` and the full pytest suite for a
PG change: their extra cost is the MongoDB parity files, which CI no
longer runs. Read every `.rc` that is not 0, and the log beside it.

- **Integration mode: `scripts/gate_pg.sh --fast`.** It skips `pg-suites`
  (20-27 of the gate's ~40 min), which CI's pg-oracle job runs on the
  integration branch's PR before anything reaches `main`, and narrows the
  backlog verify to the test files the change touched (the full sweep
  was 28 of a fast gate's 36 min; Joe, 2026-11-28). CI's backlog shards
  sweep every file on the snapshot PR. Default mode
  keeps the full gate: that PR's CI runs the same list, but a full local
  run saves a wasted CI round. The step 4 test for a changed answer covers
  the part of `pg-suites` a fix is most likely to break, so run it before
  the fast gate.
- The cheap checks (fmt, lint, ruff) run first and stop the gate when one
  fails, in seconds. Fix and rerun.
- **After a failure, rerun only what the fix can reach.** A format or lint
  fix: `scripts/gate_pg.sh --only fmt` (or `lint`, `ruff-format`, ...;
  comma-separated), and read its table of every step on record. A fix to
  code or tests: the whole gate again (with `--fast` in integration mode).

**RM backlog: run `scripts/gate_rm.py`** through `scripts/detached_run.py`,
and wait for it. It runs what CI runs for the Rust MongoDB server -- the
clean workspace and every WiredTiger-linked crate, both server builds from
HEAD, the `test` job's selection less the files CI deliberately does not
run, the `storage-engine` job's named files (read from `test.yml`), the
concurrency invariants, the backlog verify with `--regressions` and
`tests/mongod_live/` against mongod 8.2, lint and ruff -- with the same
`.scratch/gate/<step>.rc` files and `gate=0|1` as `gate_pg.sh`. It replaces
`rust-gate` and the full pytest suite, whose extra cost is the deprecated
Python servers' tests and the parity suites CI no longer runs. A change to
the shared storage crates also runs `scripts/gate_pg.sh --storage`, since
the PG server links them.

- **Integration mode: `scripts/gate_rm.py --fast`** (Joe, 2026-11-28). It
  leaves the full backlog verify (~17 min of a ~50 min gate) to CI's
  `mdb-binary (backlog)` job on the rm-batch snapshot PR, and runs in its
  place `backlog-touched`: the `backlog_fixed` tests of the `tests/backlog/`
  files the work changes, where the item's re-marked gap test lives.
  `tests/mongod_live/` and every other step still run. A regression in a
  backlog file the work did not touch is then found on the snapshot PR,
  which the lander bisects. Default mode keeps the full verify.
- **It scopes itself by the diff** from `origin/rm-batch` / `origin/main`.
  The storage crate's two test runs (~9 min) run only when the work touches
  `crates/secantus-storage/`, `secantus-wt`, `secantus-wiredtiger-sys`,
  `cmake/` or `vendor/wiredtiger`. The PostgreSQL server's test files
  (`tests/test_rust_pg*.py`, `test_pgserver_embedded.py`) leave
  `ci-selected` unless `tools/ci_pg_needed.py` says the change can reach
  that server (they ran whenever the lane held a `secantusd-pg`, 400-850 s
  against ~100 s). `--full` runs both anyway. Skipped steps are recorded
  as `skipped`, not passed.
- **It starts with `backlog-ids`** (`tools/backlog.py check-ids`): a
  Backlog-ID the work adds that it did not reserve fails here, not as a
  duplicate on the snapshot PR.
- **Actions mode (trial, Joe, 2026-11-28).** When the worktree holds
  `.scratch/gate-actions` (or `SECANTUS_GATE=actions` is set), the gate runs
  `backlog-ids`, lint and ruff here, and its `actions` step runs every build
  and test step on CI's `Tests` workflow instead (`scripts/gate_actions.py`):
  it pushes a snapshot of the working tree to a `gate/...` branch, dispatches
  `test.yml` there, waits (~15-20 min), and deletes the branch. Your index and
  HEAD are untouched, so commit afterwards as usual. A red job's log is saved
  as `.scratch/gate/actions-<job>.log`: read it as you would a step's log.
  **Both MongoDB lanes gate this way since 2026-12-03** (Joe), after the
  trial: lane 2's items took a median 30 min against lane 1's 44 on the
  local gate, a MongoDB-only gate run finishes in ~18 min with no Mac cores,
  and the local `mongod-live` step (577 s) barely moved with more workers
  (502 s at 6) or `--dist loadfile` (547 s). Delete a lane's marker to send
  it back to the local gate. **Keep lockfiles out of the snapshot**: any
  `Cargo.lock` change makes CI run the four `pg-oracle` jobs
  (`tools/ci_pg_needed.py`), ~10 min more; a stale committed lockfile that a
  local build rewrites does it to every item.
  After a fix, rerun `--only actions` (with `lint,ruff-format` too when they
  failed). It runs on Linux, the exemplar: a Linux-only difference shows up
  here, not on the snapshot PR.
- **After a failure, rerun only the failed steps:**
  `scripts/gate_rm.py --only mongod-live,lint` keeps the other steps on
  record and fails unless every recorded step is green. A fix to code
  usually needs `binary-build,server-build` in the list too, or the suites
  run against the old build.

Read every `.rc` that is not 0, and the log beside it; do not trust an exit
code taken through a pipe or a trailing `echo`. Expected from the backlog
step: this item gone, no `REGRESSED`, no new `FIXED?` or `BROKEN`. Under
`--fast`, `backlog` reads `skipped` and `backlog-touched` must be 0 (or
`skipped` when no backlog test file changed). Its run includes the item's
own regression test, so also run that test by node id before the gate.

A failure is a bug to fix, never a test to skip (CLAUDE.md "Never ignore or
discount an error").

## 7. Commit, PR, CI, merge (`batch-worktree`, `ci-check`)

**Integration mode** replaces this step's PR, CI and merge:

```bash
git status --short          # read it: no build output, no .scratch/
git add <paths> && git commit -m "<server>: <headline> (<ID>)"
git fetch -q origin <branch> && git rebase origin/<branch>
# the overlap test below goes HERE, before the push
git push origin HEAD:<branch>   # fast-forward only, never --force
```

- One commit per item, so a red batch run can be bisected to it.
- **Never chain the rebase and the push in one command.** The overlap test
  between them decides whether you may push at all; a re-gate after the
  push lands an unchecked combination on `<branch>` first (RM-1038 and
  RM-985 pushed, then re-gated, on 2026-12-05).
- If the rebase moved anything (another lane landed first), rerun the gate
  (`--fast`) only when the rebase had a conflict or the commits it brought
  in touch a file yours touches:
  `git diff --name-only <old base> origin/<branch>` against
  `git show --name-only --format= HEAD`. Otherwise push: the batch PR's CI
  checks the commits together. A rejected push means the same: fetch,
  rebase, the same overlap test, push again. (A session gated three times
  for other lanes' unrelated commits, 150 min, on 2026-11-06.)
- **Prose does not count as overlap.** Every item edits
  `tasks/backlog-rust-*.md`, and most add a `changelog.d/` fragment, so
  counting them would re-gate after every landing of the other lane (RM-332
  rebased and re-gated three times for RM-330, RM-350 and RM-319 on
  2026-11-08). When the only files both sides touch are those (a conflict
  resolved in them included), run `tests/test_backlog_markers.py`, which
  catches two lanes filing the same ID, and `python tools/backlog.py verify
  --file backlog-rust-mongodb.md --id <your ID>` (the PG file for an RP
  item), then push. An overlap in code or tests, or a conflict in one,
  still re-gates.
- Check the landing: `git log origin/<branch> --oneline -1` is your commit.
  Put this line in your final report exactly, plain text, sha unformatted
  (`scripts/fix_many.sh` reads it to decide whether the item landed, and
  stops the batch when it cannot find it):
  `landed on <branch> at <sha>` (no PR number). Then step 8.

```bash
git status --short          # read it: no build output, no .scratch/
git add <paths> && git commit -m "<server>: <headline> (<ID>)"
git push && gh pr create --base main --title "..." --body "... Fixes <ID> ..."
```

- Watch the PR's own run with `scripts/wait_ci.sh <N>`, in the background
  (exit 0 green, 1 red, 2 timed out, 3 the PR conflicts with main: rebase
  onto origin/main, push, and wait again; 5 GitHub could not be
  read, which says nothing about the PR: run it again). Do not write your own polling loop:
  two hand-written ones wedged for half an hour each on 2026-10-31. Fix
  every red check and push again (`ci-check`).
- Merge only after `gh pr checks <N>` is all green: `gh pr merge <N>
  --squash`. Then check `gh pr view <N> --json state` says `MERGED`, and
  grep `origin/main` for the deliverable (a merged PR is not landed
  content).

## 8. Tear down (same session)

Remove the worktree (in the background, it is large), then `git branch -D`
and `git push origin --delete <slug>`, only after `MERGED` (integration
mode: after your commit is on `origin/<branch>`).

**Lane mode: keep the worktree.** `git switch --detach`, then delete the
branch locally and on origin as above, stop the servers and private
cluster you started, and remove `.scratch/gate` and your probe stores.
Leave `target/` and `.venv`: the lane's next item builds on them. Delete what you
put in `.scratch/`, and stop every background task of yours that is still
running (see "Headless", above). Report: the item, what was wrong, the fix, the test that
pins it, the PR number, and anything filed along the way.

## Stop and report instead of merging when

- the item needs one of Joe's decisions;
- CI stays red on something you cannot root-cause;
- the fix widened into the other server's code beyond the shared crates;
- a gate could not run (say which and why, never "green").
