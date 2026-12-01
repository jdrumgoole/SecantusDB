#!/usr/bin/env bash
# Report a scheduled CI run that did not pass, as a GitHub issue.
#
#   scripts/weekly_alert.sh <conclusion> <run-url> <run-date>
#
# Run by .github/workflows/weekly-alert.yml when a scheduled Tests run ends
# (RM-014: nobody watched the weekly run, and it was red for hours).
# Comments on the open issue if there is one, else opens it, so a run of bad
# weeks is one issue. Closing it is a person's job: a green week does not
# say that the failure was looked at. Any `gh` failure fails this script,
# and so the workflow run: an alert that was not sent must not read as sent.
set -euo pipefail

conclusion=${1:?usage: $0 <conclusion> <run-url> <run-date>}
url=${2:?run url}
date=${3:?run date}
title="The weekly Tests run did not pass"

if [[ "$conclusion" == success ]]; then
    echo "the weekly run passed: nothing to report"
    exit 0
fi

body="The scheduled Tests run of $date ended \`$conclusion\`: $url"
if [[ "$conclusion" == cancelled ]]; then
    body+=$'\n\n'"A cancelled run may have checked nothing. Look at which jobs ran, and start it again (Actions, Tests, Run workflow)."
fi

# By exact title among the open issues this workflow's own account opened:
# an issue anyone can open must not be able to swallow the alert.
number=$(gh issue list --state open --author "app/github-actions" --limit 200 \
    --json number,title \
    --jq "[.[] | select(.title == \"$title\")][0].number // empty")
if [[ -n "$number" ]]; then
    gh issue comment "$number" --body "$body"
else
    gh issue create --title "$title" --body "$body"
fi
