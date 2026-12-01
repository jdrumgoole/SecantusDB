# shellcheck shell=bash
# Sourced by wait_ci.sh and land_batch.sh: `gh` reads that survive a short
# network failure (RM-825).
#
#   gh_once ARGS...    run `gh ARGS` once; print its output only if it passed.
#                      On an HTTP error gh prints the response body on stdout,
#                      which a caller would read as its answer.
#   gh_retry ARGS...   gh_once, up to 5 times, waiting 5, 10, 20 and 40 s
#                      between tries (SECANTUS_GH_RETRY_DELAY sets the first
#                      wait). Fails when every try did. gh's own message and
#                      each retry go to stderr.
#
# Only for calls that change nothing: a failed write may have happened.

gh_once() {
    local out rc
    out=$(gh "$@")
    rc=$?
    [[ $rc -eq 0 ]] || return "$rc"
    printf '%s\n' "$out"
}

gh_retry() {
    local delay=${SECANTUS_GH_RETRY_DELAY:-5} try rc
    for try in 1 2 3 4 5; do
        gh_once "$@" && return 0
        rc=$?
        if [[ $try -lt 5 ]]; then
            echo "$(date '+%T') gh $1 $2 failed (exit $rc), try $try of 5; retrying in ${delay}s" >&2
            sleep "$delay"
            delay=$((delay * 2))
        fi
    done
    echo "$(date '+%T') gh $1 $2 failed (exit $rc) on all 5 tries" >&2
    return "$rc"
}
