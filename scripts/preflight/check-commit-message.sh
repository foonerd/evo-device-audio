#!/usr/bin/env bash
#
# check-commit-message.sh — scan the next commit message only.
#
# Does not walk history. The 21 public messages that already
# carry rig identity stay; rewriting them is a force-push and
# is not this gate. Call as a commit-msg hook (first argument
# is the message file) or from pre-tag-check against HEAD.
#
# Usage:
#   check-commit-message.sh [MESSAGE_FILE]
#   check-commit-message.sh --head

set -euo pipefail

if [[ "${1:-}" == "--head" ]]; then
    BODY="$(git log -1 --format=%B)"
elif [[ -n "${1:-}" ]]; then
    BODY="$(cat "$1")"
else
    echo "check-commit-message: pass a message file or --head" >&2
    exit 2
fi

# `ADR-`, `R-` and `PD-` are the three internal identifier families
# the file gate already refuses in source. A commit message is
# published surface too, so it refuses them as well — a residual or
# parked-decision number reached history through the message while
# only `ADR-` was listed here. All three carry a leading word
# boundary so an unrelated token ending in the letter (`SENSOR-042`)
# cannot false-hit.
#
# The two literals after them are the validation fleet's own
# wireless network names — the network the rigs join and the hotspot
# name one unit derives from its address. Same class the file gate
# carries, and deliberately two literals rather than a pattern
# shaped like "any SSID" or "any MAC": a message legitimately
# describes wireless work, and a generic pattern would refuse the
# describing. Illustrative names built from the documented sample
# address are not devices and are not matched.
PATTERN='192\.0\.2\.[0-9]{1,3}|rig-one|rig-two|rig-three|evouser@|maintainer@|maintainer@example|SESSION_LOG [0-9]{4}-|\bADR-[0-9]{3,}|\bR-[0-9]{3,}|\bPD-[0-9]{3,}|Example Spot|evo-0000|first cut|swap later|deferred to later|follow-on release|later release|future release'

# DCO / Signed-off-by trailers already carry the maintainer
# address on every historical commit. That is identity in the
# trailer, not a leak in the message prose. Strip them so this
# gate can scan HEAD without failing the 21 we left in place.
BODY="$(printf '%s\n' "${BODY}" | grep -vE '^Signed-off-by:' || true)"

HITS="$(printf '%s\n' "${BODY}" | grep -nE "${PATTERN}" || true)"
if [[ -n "${HITS}" ]]; then
    echo "COMMIT MESSAGE LEAK."
    echo
    echo "This message carries rig identity or journal voice."
    echo "Rewrite the subject/body; do not name lab hosts, IPs,"
    echo "service users, or decision-record identifiers."
    echo
    printf '%s\n' "${HITS}"
    exit 1
fi

echo "commit-message check: clean."
exit 0
