"""Did the nightly security review do its work, not only write its report?

    python scripts/check_security_review.py <execution log> <audit directory>

From 2026-12-20 to 12-30 the review ran for two minutes a night, delegated to
no agent, skipped both validators and still landed a report that called the
day clean. The job checked for the report alone, so it stayed green. This
checks what a review leaves behind: the agents it ran (hunters, a coverage
critic, a verifier) in the action's execution log, and the skill's two record
files, each accepted by the skill's own validator.
"""

from __future__ import annotations

import json
import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path
from typing import Any

#: One hunter, the coverage critic and one more hunter or verifier. The full
#: runs of December 2026 used 3 to 10.
MIN_AGENTS = 3

SKILL = Path(__file__).resolve().parent.parent / ".claude/skills/security-audit"
RECORDS = {
    "findings.json": "validate-findings.cjs",
    "coverage-ledger.json": "validate-coverage-ledger.cjs",
}


def _objects(value: Any) -> Iterator[dict[str, Any]]:
    stack = [value]
    while stack:
        item = stack.pop()
        if isinstance(item, dict):
            yield item
            stack.extend(item.values())
        elif isinstance(item, list):
            stack.extend(item)


def agents_run(log: Any) -> int:
    """The agents that ran to an answer: a call that was refused or failed
    reviewed nothing."""
    calls: set[str] = set()
    answered: set[str] = set()
    for item in _objects(log):
        if item.get("type") == "tool_use" and item.get("name") in ("Agent", "Task"):
            calls.add(str(item.get("id")))
        elif item.get("type") == "tool_result" and not item.get("is_error"):
            answered.add(str(item.get("tool_use_id")))
    return len(calls & answered)


def problems(log_path: Path, audit: Path) -> list[str]:
    out = []
    try:
        ran = agents_run(json.loads(log_path.read_text()))
    except (OSError, ValueError) as e:
        out.append(f"the execution log cannot be read: {type(e).__name__}")
    else:
        if ran < MIN_AGENTS:
            out.append(f"{ran} agents ran to an answer; a review needs at least {MIN_AGENTS}")
    for name, validator in RECORDS.items():
        record = audit / name
        if not record.is_file():
            out.append(f"{name} was not written")
            continue
        # Its output can quote the record, so it is not printed: the log of a
        # public repository's run is public.
        done = subprocess.run(["node", str(SKILL / validator), str(record)], capture_output=True)
        if done.returncode:
            out.append(f"{name} fails {validator}")
        elif name == "coverage-ledger.json" and not json.loads(record.read_text()):
            # Its validator takes an empty ledger; no findings is an answer,
            # nothing covered is not.
            out.append(f"{name} names nothing that was covered")
    return out


def main(argv: list[str]) -> int:
    found = problems(Path(argv[1]), Path(argv[2]))
    for problem in found:
        print(f"::error::Security review incomplete: {problem}")
    if not found:
        print("OK: the review ran its agents, and both record files are valid")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
