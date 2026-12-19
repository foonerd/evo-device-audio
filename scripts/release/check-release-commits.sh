#!/usr/bin/env bash
#
# check-release-commits.sh — read the commits and the tag a promote
# is about to publish.
#
# A promote publishes more than a tree. Every commit it adds to the
# public branch carries an author, a committer and a message, and an
# annotated tag carries a tagger and a message of its own. The leak
# scan reads files; this reads the rest. Each commit in the range,
# and the tag when one is named, must carry the release identity
# given on the command line, and no name, address or message line may
# carry a private identifier (see private-identifiers.sh). Sign-off
# lines are message lines and are read like any other.
#
# Usage:
#   check-release-commits.sh --repo DIR --range BASE..TIP \
#       --name NAME --email EMAIL [--tag TAG]
#
# A match is reported by the class it belongs to; the matching text
# is never printed. An empty range is not an error: a promote of an
# unchanged tree adds no commit, and the tag is still read.
#
# Exits 0 when clean. Exits 1 with the reasons otherwise, or when the
# private identifier list cannot be read. Exits 2 on a usage error.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# The name the private identifier list knows this repository by.
GATE_REPO="evo-device-audio"

# shellcheck source=scripts/preflight/private-identifiers.sh
source "${SCRIPT_DIR}/../preflight/private-identifiers.sh"

usage() {
    echo "usage: check-release-commits.sh --repo DIR --range BASE..TIP --name NAME --email EMAIL [--tag TAG]" >&2
    exit 2
}

REPO="" RANGE="" NAME="" EMAIL="" TAG=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --repo)  [[ $# -ge 2 ]] || usage; REPO="$2";  shift 2 ;;
        --range) [[ $# -ge 2 ]] || usage; RANGE="$2"; shift 2 ;;
        --name)  [[ $# -ge 2 ]] || usage; NAME="$2";  shift 2 ;;
        --email) [[ $# -ge 2 ]] || usage; EMAIL="$2"; shift 2 ;;
        --tag)   [[ $# -ge 2 ]] || usage; TAG="$2";   shift 2 ;;
        *) usage ;;
    esac
done
[[ -n "${REPO}" && -n "${RANGE}" && -n "${NAME}" && -n "${EMAIL}" ]] || usage
[[ "${RANGE}" == ?*..?* && "${RANGE}" != *...* ]] || usage

if ! git -C "${REPO}" rev-parse --git-dir >/dev/null 2>&1; then
    echo "release-commit check: not a git repository: ${REPO}" >&2
    exit 2
fi
for end in "${RANGE%%..*}" "${RANGE##*..}"; do
    if ! git -C "${REPO}" rev-parse --verify --quiet "${end}^{commit}" >/dev/null; then
        echo "release-commit check: FAILED, ${end} names no commit in ${REPO}." >&2
        exit 1
    fi
done

if ! load_private_identifiers "${GATE_REPO}"; then
    echo "release-commit check: FAILED, the private identifier list could not be read." >&2
    exit 1
fi

FAIL=0
report() {
    echo "release-commit check: $*" >&2
    FAIL=1
}

# scan WHAT TEXT — every line of TEXT against every private class.
scan() {
    local what="$1" text="$2" i
    for i in "${!PRIVATE_PATTERNS[@]}"; do
        if printf '%s\n' "${text}" | grep -qE -- "${PRIVATE_PATTERNS[$i]}"; then
            report "${what} carries a private identifier (${PRIVATE_LABELS[$i]})."
        fi
    done
}

field() {
    git -C "${REPO}" show -s --format="$2" "$1"
}

mapfile -t COMMITS < <(git -C "${REPO}" rev-list "${RANGE}")
for c in "${COMMITS[@]}"; do
    short="${c:0:12}"
    an="$(field "${c}" '%an')" ae="$(field "${c}" '%ae')"
    cn="$(field "${c}" '%cn')" ce="$(field "${c}" '%ce')"
    if [[ "${an}" != "${NAME}" || "${ae}" != "${EMAIL}" ]]; then
        report "commit ${short}: the author is not the release identity."
    fi
    if [[ "${cn}" != "${NAME}" || "${ce}" != "${EMAIL}" ]]; then
        report "commit ${short}: the committer is not the release identity."
    fi
    scan "commit ${short}: the author or committer" "${an}
${ae}
${cn}
${ce}"
    scan "commit ${short}: the message" "$(field "${c}" '%B')"
done

TAG_KIND="no tag named"
if [[ -n "${TAG}" ]]; then
    ref="refs/tags/${TAG}"
    if ! git -C "${REPO}" rev-parse --verify --quiet "${ref}" >/dev/null; then
        report "tag ${TAG} does not exist in ${REPO}."
        TAG_KIND="tag missing"
    elif [[ "$(git -C "${REPO}" cat-file -t "${ref}")" == "tag" ]]; then
        TAG_KIND="annotated tag read"
        tn="$(git -C "${REPO}" for-each-ref --format='%(taggername)' "${ref}")"
        te="$(git -C "${REPO}" for-each-ref --format='%(taggeremail)' "${ref}")"
        te="${te#<}"
        te="${te%>}"
        if [[ "${tn}" != "${NAME}" || "${te}" != "${EMAIL}" ]]; then
            report "tag ${TAG}: the tagger is not the release identity."
        fi
        scan "tag ${TAG}: the tagger" "${tn}
${te}"
        scan "tag ${TAG}: the message" \
            "$(git -C "${REPO}" for-each-ref --format='%(contents)' "${ref}")"
    else
        # A lightweight tag is a name for a commit and carries
        # nothing of its own.
        TAG_KIND="lightweight tag, nothing of its own to read"
    fi
    scan "tag ${TAG}: the name" "${TAG}"
fi

if [[ ${FAIL} -ne 0 ]]; then
    echo "release-commit check: FAILED. Nothing of the above may be pushed." >&2
    exit 1
fi

echo "release-commit check: clean (${#COMMITS[@]} commits in ${RANGE}; ${TAG_KIND}; ${#PRIVATE_PATTERNS[@]} private identifier classes read)."
