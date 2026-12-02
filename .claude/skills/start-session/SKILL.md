---
name: start-session
model: sonnet
description: Get a new SecantusDB session into gear — establish what is actually true about the repo and the machine before touching anything, then set up to work. Fires at the start of a session, on "let's start", "what should I work on", "get set up", "what's the state of things", or before the first substantive change. Holds the freshness checks that stop you working from a stale picture (the graphify code-graph refresh among them), the leftovers a previous session may have left running, and the claim protocol that stops two sessions building the same thing.
---

# Start by finding out what is true, not what you remember

Everything below is a check, not a ritual. Each one exists because starting
without it has cost real work here: a duplicated feature, a measurement against
a moving tree, an hour spent on a bug someone already fixed.

The symmetric skill is **`close-session`**. What that one records at the end,
this one reads at the beginning.

## 1. The repo is probably not where you think

```bash
git fetch origin --prune
git status --short                 # uncommitted work? whose?
git log --oneline -1 && git log --oneline -1 origin/main
git worktree list
git stash list
```

- **Local `main` has been more than 100 commits behind `origin/main`.** Branch
  feature work off `origin/main`, not off whatever your checkout happens to hold.
- **Uncommitted changes you did not make belong to a parallel session** — this
  repo runs several at once. Do not stash, reset, or commit them. Check
  `git stash list` too, and leave entries you did not create alone.
- **A worktree you did not create is someone else's live work.** Never remove
  one to tidy up.
- If your own last session left something uncommitted here, land or stash it
  before starting anything new: a parallel session's `git reset --hard` will
  take it.

## 1a. Refresh the code graph (graphify)

The main checkout holds a graphify knowledge graph of the repo
(`graphify-out/`, git-ignored). It is only useful while it is current: a
stale one points at code that has moved. Refresh it every session, after
step 1, with the main checkout at `origin/main`:

```bash
cd "$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")"  # main checkout
git status --short          # clean (submodule noise aside)? then:
git pull --ff-only -q
command -v graphify || uv tool install graphifyy   # ~/.local/bin/graphify
graphify update .
```

- **A machine with no `graphify-out/` yet** (a fresh clone, a new box)
  builds the whole graph with the same `graphify update .`; it reads
  `.graphifyignore` (vendor, website, scratch) and takes several minutes
  rather than seconds. The checkout's path differs between machines
  (`/Users/jdrumgoole/GIT/SecantusDB` on the Macs,
  `/home/jdrumgoole/projects/GIT/SecantusDB` on Linux), so never write it
  out: derive it from `git rev-parse --git-common-dir` as above.

- **Code only, no LLM, no tokens.** It re-extracts the changed files' ASTs
  and rebuilds the graph: 43 s for 515 files after three weeks' drift
  (2026-11-11). It writes nothing but `graphify-out/`.
- **Do not pull a dirty main checkout** to refresh it: uncommitted changes
  there belong to a parallel session (step 1). Update the graph as it is
  and say it may lag `origin/main`.
- **The warning that community labels changed is not a failure.** `graphify
  label` would rename them with the LLM; the session does not need it.
- **Run it in the main checkout only**, never a worktree, where the graph
  would be a second 160 MB copy. From a worktree, query the main one:
  `graphify query "..." --graph "$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/graphify-out/graph.json"`.
- **If the update fails, say so and work from grep.** Do not query a graph
  you could not refresh as though it were current.

How to use it is in CLAUDE.md ("Tooling"): structure questions go to the
graph, literal strings to grep.

## 2. The machine may still be running the last session

Run **`close-session` §6's four-pass gate** — the same sweep that should have
left the box clean, used here to find out whether it did — plus:

```bash
uptime                             # load should be near idle
df -h /                            # WiredTiger stores are large
```

A name-only `pgrep` is not enough to open on: a server launched from a script
(`Python launch_sd.py --port 27102`) matches no daemon pattern, and waiter
shells match none at all. On 2026-09-29 the box carried three servers and three
sleep-loop waiters that a name sweep would have missed — one of the waiters
twenty days old.

A leftover daemon holding a port, or a pytest backlog inflating every later
run's exit time, will be blamed on your change if you don't notice it first.
**`session-cleanup`** has the attribution rules — age, storage path, the
snapshot id in a `zsh -c` cmdline — for deciding what is yours before you kill
anything. A process older than your session is not yours, and one whose owning
session is still alive is not yours either, however old it looks.

## 3. Read the record, then distrust it enough to check

- `tasks/remaining-work-plan.md` — phases and what is claimed done.
- `tasks/backlog-*.md` — the honest list of divergences, one file per server
  (`tasks/backlog.md` is the index); each file's header says why.
- `git log --oneline -20` — what landed while you were away, which is often the
  answer to "is this still open?".

**Re-verify an item by reproducing it before you build anything.** The backlog
lags reality in both directions: entries here have described work as remaining
that was already done, and have understated bugs by naming one symptom of
several. Several campaigns were planned off text and found substantially
finished when measured.

## 4. Claim before you build

Two sessions have independently built the same thing here more than once.

```bash
git ls-remote --heads origin          # someone's branch on your item?
gh pr list --state open --json number,title,headRefName
```

A matching branch or open PR means another session holds it — pick something
else. To claim: create the branch and **push it immediately, before the first
real commit**. An unpushed local branch is invisible and claims nothing. The
setup, venv provisioning and landing sequence are in **`batch-worktree`**.

## 5. Know which reference server you are measuring against

Findings come from executing against a real server, so establish which one
before you draw conclusions:

```bash
which mongod && mongod --version | head -1
```

**mongod 8.x is the only version SecantusDB targets** (CLAUDE.md). `PATH` gave
**8.2.1** on 2026-08-31, with **8.2.11 installed separately** at
`/opt/homebrew/opt/mongodb-community@8.2.11/bin/mongod` — put that first on
`PATH` to probe against it. If `PATH` gives 6.0,
`tests/test_mongod_differential.py` **silently skips**, so a green local run of
that file means it did not run.

**Check the version rather than trusting any line that names one — this one
included.** CLAUDE.md and the plan both asserted 8.2.11 on `PATH` with 6.0.16
and 8.3.4 at keg paths; the box actually had one mongod, and the two keg paths
were aliases for the same build. A *patch* bump has changed an error message
here before, so record `mongod --version` alongside any measurement. The probe
recipe, normalisation rules and version hazards are in **`differential-probe`**.

## Before the first substantive change

Say what you found: which commit you are on, whether anything was already
running, what you are claiming, and — if the plan or backlog pointed you at it —
whether you reproduced it. An item you could not reproduce is a finding worth
reporting on its own.
