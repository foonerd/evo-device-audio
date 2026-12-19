#!/usr/bin/env bash
#
# check-public-leaks.sh — fail-fast guard against journal-voice and
# rig-identity leaks in evo-device-audio.
#
# This repository is PUBLIC. Everything committed here is published,
# including paths no release script copies, so the gate scans every
# committed path rather than an allow-list of directories. An
# allow-list is why rig hostnames and a service-user string reached
# published history unflagged: the files carrying them were simply
# outside the scanned set.
#
# Two classes, one gate:
#
#   Journal voice — decision-record identifiers, engineering-side
#   document names, release-prep narrative. Public source describes
#   what the system does, not which internal document decided it.
#   These classes are general patterns and are written below.
#
#   Private identifiers — the addresses, host names, accounts and
#   network names of the infrastructure a release is validated on,
#   and maintainer contact details. A gate that spells these out
#   publishes them, so none is written here. They are read from the
#   private identifier list (see private-identifiers.sh); a release
#   step that cannot read the list fails.
#
# Exemptions:
#
#   1. The guard family — this script and the three beside it — is
#      exempt from the journal-voice classes, because it has to
#      contain the patterns it forbids and the samples its positive
#      controls plant. It is NOT exempt from the private classes:
#      no private identifier belongs in any file, a guard included.
#   2. Vendored third-party trees (*/import/*, */vendor/*) are
#      exempt from the journal-voice classes only. Those files are
#      upstream sources we neither wrote nor may rewrite, so
#      scoring their vocabulary would be scoring somebody else's
#      prose. The private classes still apply to them.
#
# What is scanned:
#
#   (no argument)  every committed path of this repository.
#   --tree DIR     every file under DIR, read from the file system.
#                  For a tree that is not a git checkout, such as the
#                  staging copy the promote extracts from the tag.
#
#   --public-classes-only
#                  skip the private classes and say so in the verdict.
#                  For a checkout that cannot hold the private list,
#                  such as a contributor's clone of the public
#                  repository. No release step passes it.
#
# File contents are scanned, and so are the path names themselves.
# Reading no file is a failure in both modes: a gate that scanned
# nothing has shown nothing.
#
# Exits 0 when clean; 1 with a punch list, with nothing to scan, or
# when the private identifier list cannot be read; 2 on a usage
# error.

set -eo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# The name the private identifier list knows this repository by.
GATE_REPO="evo-device-audio"

# shellcheck source=scripts/preflight/private-identifiers.sh
source "$(dirname "${BASH_SOURCE[0]}")/private-identifiers.sh"

usage() {
    echo "usage: check-public-leaks.sh [--tree DIR] [--public-classes-only]" >&2
    exit 2
}

TREE=""
PUBLIC_ONLY=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --tree)
            TREE="${2:-}"
            if [[ -z "${TREE}" || ! -d "${TREE}" ]]; then
                echo "public-leak check: --tree needs an existing directory." >&2
                exit 2
            fi
            shift 2
            ;;
        --public-classes-only)
            PUBLIC_ONLY=1
            shift
            ;;
        *)
            usage
            ;;
    esac
done

# The private classes are read before anything is scanned: a release
# step that cannot read them has no business reporting on the rest.
PRIVATE_LABELS=()
PRIVATE_PATTERNS=()
if [[ ${PUBLIC_ONLY} -eq 0 ]]; then
    if ! load_private_identifiers "${GATE_REPO}"; then
        echo "public-leak check: FAILED, the private identifier list could not be read." >&2
        echo "Every release step reads it. --public-classes-only is for a checkout" >&2
        echo "that cannot hold the list, and proves the journal-voice classes only." >&2
        exit 1
    fi
fi

if [[ -n "${TREE}" ]]; then
    cd "${TREE}"
else
    cd "${REPO_ROOT}"
fi

# The guard family: scripts whose whole purpose is to name the
# strings this gate forbids. Listed explicitly rather than by
# directory glob, so a new file under scripts/preflight/ is scanned
# like anything else and cannot inherit an exemption by living in the
# right folder.
GUARDS=(
    "scripts/preflight/check-public-leaks.sh"
    "scripts/preflight/check-public-leaks-positive.sh"
    "scripts/preflight/check-commit-message.sh"
    "scripts/preflight/check-commit-message-positive.sh"
)

# Every committed path, or every file under the tree. Binary files
# are skipped by grep -I.
#
# ALL_FILES is what the private classes read: everything. TRACKED is
# what the journal-voice classes read: everything but the guard
# family. The guards are taken out of the FILE LIST, not out of
# grep's output. Filtering output by a "path:" prefix looked
# equivalent and was not: grep omits the filename when handed a
# single file, which happens as soon as xargs splits the list, and
# the gate then scored its own pattern definitions.
EXCLUDE_RE="$(printf '%s\n' "${GUARDS[@]}" \
    | sed 's/[.[\*^$]/\\&/g' | paste -sd'|' -)"
if [[ -n "${TREE}" ]]; then
    SUBJECT="files under ${TREE}"
    mapfile -d '' -t ALL_FILES < <(find . -name .git -prune -o -type f -print0 \
        | sed -z 's#^\./##' | sort -z)
else
    SUBJECT="committed paths"
    mapfile -d '' -t ALL_FILES < <(git ls-files -z 2>/dev/null || true)
fi
TRACKED=()
if [[ ${#ALL_FILES[@]} -gt 0 ]]; then
    mapfile -d '' -t TRACKED < <(printf '%s\0' "${ALL_FILES[@]}" \
        | grep -zvE "^(${EXCLUDE_RE})$" || true)
fi
if [[ ${#TRACKED[@]} -eq 0 ]]; then
    echo "public-leak check: FAILED, no file to scan (${SUBJECT})." >&2
    echo "A gate that read nothing has shown nothing." >&2
    exit 1
fi

FAILURES=()

# Upstream code we import verbatim. Journal-voice patterns skip it;
# rig-identity patterns do not.
VENDORED='/(import|vendor|third_party|third-party)/'

# scope: "ours" skips vendored trees; "all" does not; "private" reads
# the guard family as well.
scan_pattern() {
    local label="$1" pattern="$2" scope="${3:-all}" matches
    local -a files=("${TRACKED[@]}")
    if [[ "${scope}" == "private" ]]; then
        files=("${ALL_FILES[@]}")
    fi
    matches=$(printf '%s\0' "${files[@]}" \
        | xargs -0 grep -HnIE -- "${pattern}" 2>/dev/null \
        || true)
    if [[ "${scope}" == "ours" && -n "${matches}" ]]; then
        matches=$(printf '%s\n' "${matches}" | grep -vE "${VENDORED}" || true)
    fi
    # The path names themselves: a published tree publishes them too.
    local names
    names=$(printf '%s\n' "${files[@]}" | grep -E -- "${pattern}" || true)
    if [[ "${scope}" == "ours" && -n "${names}" ]]; then
        names=$(printf '%s\n' "${names}" | grep -vE "${VENDORED}" || true)
    fi
    if [[ -n "${names}" ]]; then
        names=$(printf '%s\n' "${names}" | sed 's/^/(path name) /')
        matches="${matches:+${matches}
}${names}"
    fi
    if [[ -n "${matches}" ]]; then
        FAILURES+=("=== ${label} ===" "${matches}" "")
    fi
}

# ---------------------------- journal voice ----------------------------

scan_pattern "Decision-record identifiers (rewrite descriptively)" \
    '\bADR-[0-9]{3,}\b' \
    "ours"

scan_pattern "Engineering-side document names" \
    '\b(SESSION_LOG|RISKS|PARKED_DECISIONS|V0\.[0-9]+\.[0-9]+_SCOPE|VENDOR_EXTENSION_OPTIONS)\b' \
    "ours"

scan_pattern "Release-prep narrative term 'closure-debt'" \
    'closure-debt|closure debt' \
    "ours"

scan_pattern "Buildout-phase identifiers (Phase X.Y)" \
    'Phase [0-9]+\.[A-Za-z0-9]+|Phase [A-Z]\.[0-9]+' \
    "ours"

scan_pattern "Parked-decision identifiers (PD-NNN)" \
    '\bPD-[0-9]+\b' \
    "ours"

scan_pattern "Risk-register identifiers (R-NNN)" \
    '\bR-[0-9]{3,}\b' \
    "ours"

scan_pattern "GAPS document references" \
    '\bGAPS\b' \
    "ours"

# A ruling is published as the behaviour it produced, not as who
# ruled and when; editor rule files and the roles of the engineering
# side are working material.
scan_pattern "Dated owner rulings" \
    '\bOwner 20[0-9]{2}-[0-9]{2}-[0-9]{2}\b' \
    "ours"

scan_pattern "Engineering-side roles and editor mirrors" \
    'Engineering Authority|Cursor mirror:|Authority does not grant' \
    "ours"

# Scope-narrowing narrative. The bare words "defer" / "deferral" are
# NOT matched here: they name real mechanisms in this source (a
# shared-PHY deferral gate, deferred descriptor cleanup), and a gate
# that forces those to be renamed would be scoring vocabulary rather
# than leaks. Planning-voice deferral is caught where it belongs, in
# the commit-message hook.
scan_pattern "Scope-narrowing narrative in source" \
    '(first cut|swap later|smallest fix|first pass|for now, |later release|future release)' \
    "ours"

# -------------------------- private identifiers ------------------------

# Classes are added through this one call so the positive control,
# which reads the journal-voice class list out of this file, does not
# take it for a class of its own.
for i in "${!PRIVATE_PATTERNS[@]}"; do
    scan_pattern \
        "${PRIVATE_LABELS[$i]}" "${PRIVATE_PATTERNS[$i]}" "private"
done

# ------------------------------- verdict -------------------------------

if [[ ${#FAILURES[@]} -eq 0 ]]; then
    if [[ ${PUBLIC_ONLY} -eq 1 ]]; then
        echo "public-leak check: clean (${#TRACKED[@]} ${SUBJECT} scanned;" \
             "private identifier list not read: journal-voice classes only)."
    else
        echo "public-leak check: clean (${#ALL_FILES[@]} ${SUBJECT} scanned;" \
             "${#PRIVATE_PATTERNS[@]} private identifier classes read)."
    fi
    exit 0
fi

echo "PUBLIC-LEAK CHECK FAILED."
echo
echo "This repository is public. The lines below carry either"
echo "engineering-side narrative or a private identifier."
echo "Rewrite source to state the constraint or the behaviour"
echo "directly; replace addresses, host names and accounts with"
echo "a placeholder or an operator-supplied value."
echo
printf '%s\n' "${FAILURES[@]}"
echo
echo "Run again after rewriting; the gate exits 0 only when zero hits."
exit 1
