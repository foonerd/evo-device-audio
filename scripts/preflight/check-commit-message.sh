#!/usr/bin/env bash
#
# check-commit-message.sh — scan one commit message.
#
# A commit message is published with the commit. It is held to the
# same two classes as the files: journal voice, whose patterns are
# written below, and the private identifiers, which are read from
# the private identifier list (see private-identifiers.sh) and are
# written nowhere in this repository.
#
# The whole message is read, trailers included: a sign-off line is
# published like any other line.
#
# Call as a commit-msg hook (the argument is the message file) or
# from pre-tag-check against HEAD.
#
# Usage:
#   check-commit-message.sh [--public-classes-only] MESSAGE_FILE
#   check-commit-message.sh [--public-classes-only] --head
#
# --public-classes-only skips the private classes and says so. It is
# for a checkout that cannot hold the private list; no release step
# passes it.
#
# Exits 0 when clean; 1 on a hit or when the private identifier list
# cannot be read; 2 on a usage error.

set -euo pipefail

# The name the private identifier list knows this repository by.
GATE_REPO="evo-device-audio"

# shellcheck source=scripts/preflight/private-identifiers.sh
source "$(dirname "${BASH_SOURCE[0]}")/private-identifiers.sh"

PUBLIC_ONLY=0
if [[ "${1:-}" == "--public-classes-only" ]]; then
    PUBLIC_ONLY=1
    shift
fi

if [[ "${1:-}" == "--head" ]]; then
    BODY="$(git log -1 --format=%B)"
elif [[ -n "${1:-}" && "${1}" != --* ]]; then
    BODY="$(cat "$1")"
else
    echo "usage: check-commit-message.sh [--public-classes-only] MESSAGE_FILE|--head" >&2
    exit 2
fi

# `ADR-`, `R-` and `PD-` are the three internal identifier families
# the file gate already refuses in source. A commit message is
# published surface too, so it refuses them as well. All three carry
# a leading word boundary so an unrelated token ending in the letter
# (`SENSOR-042`) cannot false-hit.
PATTERN='SESSION_LOG [0-9]{4}-|\bADR-[0-9]{3,}|\bR-[0-9]{3,}|\bPD-[0-9]{3,}|first cut|swap later|deferred to later|follow-on release|later release|future release'

PRIVATE_PATTERNS=()
if [[ ${PUBLIC_ONLY} -eq 0 ]]; then
    if ! load_private_identifiers "${GATE_REPO}"; then
        echo "commit-message check: FAILED, the private identifier list could not be read." >&2
        echo "--public-classes-only is for a checkout that cannot hold the list." >&2
        exit 1
    fi
fi

HITS="$(printf '%s\n' "${BODY}" | grep -nE -- "${PATTERN}" || true)"
for private in "${PRIVATE_PATTERNS[@]}"; do
    more="$(printf '%s\n' "${BODY}" | grep -nE -- "${private}" || true)"
    if [[ -n "${more}" ]]; then
        HITS="${HITS:+${HITS}
}${more}"
    fi
done

if [[ -n "${HITS}" ]]; then
    echo "COMMIT MESSAGE LEAK."
    echo
    echo "This message carries a private identifier or journal voice."
    echo "Rewrite the subject/body; do not name hosts, addresses,"
    echo "accounts, people, or decision-record identifiers."
    echo
    printf '%s\n' "${HITS}" | sort -u
    exit 1
fi

if [[ ${PUBLIC_ONLY} -eq 1 ]]; then
    echo "commit-message check: clean (private identifier list not read: journal-voice classes only)."
else
    echo "commit-message check: clean (${#PRIVATE_PATTERNS[@]} private identifier classes read)."
fi
exit 0
