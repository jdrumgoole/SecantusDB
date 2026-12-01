#!/usr/bin/env bash
# Move aside the apt sources no job installs from, so one that refuses cannot
# fail `apt-get update` for the packages a job does need.
#
# The runner image ships packages.microsoft.com. On 2026-11-27 it answered
# 403 to InRelease on every attempt (runs 45966663001 and 45998998087) while
# the Ubuntu archive and repo.mongodb.org answered fine. Retries cannot fix
# that, and ignoring update failures would hide one in a source a job needs.
#
# Only a file whose every active URI is that host is moved: a file that also
# names another repository is left alone. apt silently ignores `.disabled`.
#
# Usage: disable-unused-sources.sh [sources.list.d directory]
set -euo pipefail

dir="${1:-/etc/apt/sources.list.d}"

shopt -s nullglob
for file in "${dir}"/*.list "${dir}"/*.sources; do
  # Active lines only: a commented-out entry is not a source. `|| [ $? -eq 1 ]`
  # accepts "no match" and still fails on a file that cannot be read.
  active="$(grep -vE '^[[:space:]]*#' "${file}" || [ $? -eq 1 ])"
  uris="$(grep -oE '[a-z+]+:/[^][:space:]]*' <<<"${active}" || [ $? -eq 1 ])"
  # "Signed-By: /path" and "[signed-by=/path]" hold no scheme, so no match.
  grep -qE '^https?://packages\.microsoft\.com(/|$)' <<<"${uris}" || continue
  if grep -qvE '^https?://packages\.microsoft\.com(/|$)' <<<"${uris}"; then
    echo "keeping ${file}: it also names another repository"
    continue
  fi
  echo "disabling ${file}: no job installs from packages.microsoft.com"
  if [ -w "${dir}" ]; then
    mv "${file}" "${file}.disabled"
  else
    sudo mv "${file}" "${file}.disabled"
  fi
done
