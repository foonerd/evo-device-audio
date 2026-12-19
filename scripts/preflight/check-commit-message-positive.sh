#!/usr/bin/env bash
#
# check-commit-message-positive.sh — prove the commit-message gate
# fires.
#
# A clean run of check-commit-message.sh is not evidence. It is a
# negative from an instrument nobody has shown can report a
# positive, and a pattern that matches nothing passes every message
# ever written. One wrong escape is all it takes: a doubled
# backslash inside the single-quoted pattern turns an escaped
# parenthesis into a literal backslash and a group, and the
# alternative then matches nothing at all while still looking
# present.
#
# Journal voice: this reads the alternatives out of the gate's own
# pattern, plants a sample for each one in an otherwise clean
# message, and asserts the gate refuses it and names the planted
# text. An alternative added to the gate without a sample here fails
# this control rather than passing unproven.
#
# Private identifiers: the samples are read from the private
# identifier list, so nothing private is written in this file. Each
# class's sample is planted in the body and, once, in a sign-off
# line. The handling of the list is proved with a stand-in list made
# here: with no list the gate fails, and --public-classes-only says
# the private classes were not read.
#
# Usage:
#   check-commit-message-positive.sh [--public-classes-only]
#
# Without the flag the private identifier list is required and each
# of its classes is proved. With it, only the stand-in list is used.
#
# Nothing is committed and no history is read: the gate is handed
# message files in a temporary directory.
#
# Exits 0 only when every alternative and class is proved and a
# clean message still passes.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
GATE="${REPO_ROOT}/scripts/preflight/check-commit-message.sh"
LIB="${REPO_ROOT}/scripts/preflight/private-identifiers.sh"
if [[ ! -x "${GATE}" || ! -f "${LIB}" ]]; then
    echo "message-positive: gate or list reader missing under scripts/preflight" >&2
    exit 1
fi

PUBLIC_ONLY=0
case "${1:-}" in
    "") ;;
    --public-classes-only) PUBLIC_ONLY=1 ;;
    *)
        echo "usage: check-commit-message-positive.sh [--public-classes-only]" >&2
        exit 2
        ;;
esac

# shellcheck source=scripts/preflight/private-identifiers.sh
source "${LIB}"

GATE_REPO="$(sed -n 's/^GATE_REPO="\(.*\)"$/\1/p' "${GATE}")"
if [[ -z "${GATE_REPO}" ]]; then
    echo "message-positive: the gate names no repository (GATE_REPO)." >&2
    exit 1
fi

REAL_LIST="${EVO_PRIVATE_IDENTIFIER_LIST:-}"
if [[ ${PUBLIC_ONLY} -eq 0 && -z "${REAL_LIST}" ]]; then
    echo "message-positive: EVO_PRIVATE_IDENTIFIER_LIST is not set." >&2
    echo "The private classes cannot be proved without the list." >&2
    echo "--public-classes-only proves the mechanism with a stand-in list." >&2
    exit 1
fi

# The gate's pattern, read from the gate so the two cannot drift.
PATTERN="$(sed -n "s/^PATTERN='\(.*\)'\$/\1/p" "${GATE}")"
if [[ -z "${PATTERN}" ]]; then
    echo "message-positive: no PATTERN found in ${GATE}" >&2
    exit 1
fi

# Alternatives are split on `|`, which is only sound while no
# alternative carries a group of its own. An unescaped `(` would
# mean a `|` inside it belongs to that group rather than separating
# alternatives, and the split would produce fragments that match
# nothing. Fail rather than split unsoundly.
if grep -qE '(^|[^\])\(' <<<"${PATTERN}"; then
    echo "message-positive: the pattern carries an unescaped group;" >&2
    echo "splitting it on '|' would be unsound. Either escape the" >&2
    echo "parenthesis or teach this control to parse groups." >&2
    exit 1
fi

# Sample text for each alternative, as two parallel lists rather
# than a `case`: a case label is a glob, and alternatives carry
# `[0-9]` and other characters a glob would reinterpret.
#
# Keys are the alternatives exactly as they appear in the gate.
SAMPLE_KEYS=(
    'SESSION_LOG [0-9]{4}-'
    '\bADR-[0-9]{3,}'
    '\bR-[0-9]{3,}'
    '\bPD-[0-9]{3,}'
    'first cut'
    'swap later'
    'deferred to later'
    'follow-on release'
    'later release'
    'future release'
)
SAMPLE_VALS=(
    'SESSION_LOG 2026-'
    'ADR-0161'
    'R-042'
    'PD-017'
    'first cut'
    'swap later'
    'deferred to later'
    'follow-on release'
    'later release'
    'future release'
)

sample_for() {
    local want="$1" i
    for i in "${!SAMPLE_KEYS[@]}"; do
        # POSIX string equality: `[[ = ]]` would glob the right side.
        if [ "${SAMPLE_KEYS[$i]}" = "${want}" ]; then
            printf '%s' "${SAMPLE_VALS[$i]}"
            return 0
        fi
    done
    return 1
}

WORKDIR="$(mktemp -d "${TMPDIR:-/tmp}/message-positive.XXXXXX")"
# shellcheck disable=SC2329  # run by the trap
cleanup() { rm -rf "${WORKDIR}"; }
trap cleanup EXIT

# The sample is put together at run time, so that no file of this
# repository carries a string the stand-in class matches.
STANDIN_LIST="${WORKDIR}/standin-list.tsv"
printf '%s\t%s\t%s\n' "Stand-in class" 'zz-standin-[0-9]+' "zz-standin-$((3 + 4))" \
    > "${STANDIN_LIST}"
export EVO_PRIVATE_IDENTIFIER_LIST="${STANDIN_LIST}"

# A message with nothing to find, used both as the carrier for each
# plant and as the unplanted case.
CLEAN_SUBJECT='fix(scope): describe the change'
CLEAN_BODY='Ordinary prose that names no host, no account and no
internal identifier.'

write_message() {
    local extra="$1"
    {
        printf '%s\n\n%s\n' "${CLEAN_SUBJECT}" "${CLEAN_BODY}"
        if [[ -n "${extra}" ]]; then
            printf '\n%s\n' "${extra}"
        fi
    } >"${WORKDIR}/message.txt"
}

# must_refuse WHAT PLANTED_LINE NEEDLE — the gate refuses the message
# and its output names the needle.
must_refuse() {
    local what="$1" line="$2" needle="$3"
    write_message "${line}"
    if bash "${GATE}" "${WORKDIR}/message.txt" >"${WORKDIR}/planted.out" 2>&1
    then
        echo "message-positive: planted ${what} was ACCEPTED." >&2
        cat "${WORKDIR}/planted.out" >&2
        exit 1
    fi
    # Refusing is not enough on its own: the gate must have refused
    # because of the planted text, not because of something else in
    # the carrier message.
    if ! grep -Fq -- "${needle}" "${WORKDIR}/planted.out"; then
        echo "message-positive: ${what} was refused without naming the planted text." >&2
        cat "${WORKDIR}/planted.out" >&2
        exit 1
    fi
}

# The unplanted case first: if a clean message is refused, every
# assertion below would pass for the wrong reason.
write_message ''
if ! bash "${GATE}" "${WORKDIR}/message.txt" >"${WORKDIR}/clean.out" 2>&1
then
    echo "message-positive: a clean message was REFUSED." >&2
    cat "${WORKDIR}/clean.out" >&2
    exit 1
fi

PROVED=0
IFS='|' read -r -a ALTERNATIVES <<<"${PATTERN}"
for alt in "${ALTERNATIVES[@]}"; do
    [[ -z "${alt}" ]] && continue
    if ! sample="$(sample_for "${alt}")"; then
        echo "message-positive: no plant for: ${alt}" >&2
        echo "The gate defines this alternative and nothing here" >&2
        echo "triggers it, so it would pass unproven. Add a sample" >&2
        echo "to SAMPLE_KEYS / SAMPLE_VALS." >&2
        exit 1
    fi
    must_refuse "the alternative ${alt}" "${sample}" "${sample}"
    PROVED=$((PROVED + 1))
done
if [[ "${PROVED}" -eq 0 ]]; then
    echo "message-positive: no alternatives were proved." >&2
    exit 1
fi

# prove_private ROUND — every class of the list in force, in the body
# and, for the first class, in a sign-off line.
PROVED_PRIVATE=0
prove_private() {
    local round="$1" i
    if ! load_private_identifiers "${GATE_REPO}" 2>"${WORKDIR}/load.err"; then
        echo "message-positive: ${round}: the list cannot be read." >&2
        cat "${WORKDIR}/load.err" >&2
        exit 1
    fi
    for i in "${!PRIVATE_SAMPLES[@]}"; do
        must_refuse "${round} class $((i + 1))" \
            "${PRIVATE_SAMPLES[$i]}" "${PRIVATE_SAMPLES[$i]}"
    done
    must_refuse "${round} class 1 in a sign-off line" \
        "Signed-off-by: ${PRIVATE_SAMPLES[0]}" "${PRIVATE_SAMPLES[0]}"
    PROVED_PRIVATE=${#PRIVATE_SAMPLES[@]}
}

prove_private "stand-in list"

# No list, and no flag saying the list cannot exist: the gate fails
# even on a clean message.
write_message ''
if env -u EVO_PRIVATE_IDENTIFIER_LIST bash "${GATE}" "${WORKDIR}/message.txt" \
    >"${WORKDIR}/unset.out" 2>&1; then
    echo "message-positive: the gate PASSED with no private identifier list." >&2
    cat "${WORKDIR}/unset.out" >&2
    exit 1
fi
# With the flag it passes, and says what it did not read.
if ! env -u EVO_PRIVATE_IDENTIFIER_LIST bash "${GATE}" --public-classes-only \
    "${WORKDIR}/message.txt" >"${WORKDIR}/public.out" 2>&1; then
    echo "message-positive: --public-classes-only REFUSED a clean message." >&2
    cat "${WORKDIR}/public.out" >&2
    exit 1
fi
if ! grep -Fq "private identifier list not read" "${WORKDIR}/public.out"; then
    echo "message-positive: --public-classes-only passed without saying the list was not read." >&2
    cat "${WORKDIR}/public.out" >&2
    exit 1
fi

if [[ ${PUBLIC_ONLY} -eq 1 ]]; then
    echo "message-positive: ${PROVED} alternatives and the stand-in list caught; sign-off lines read;" \
         "a missing list fails; clean message passes." \
         "The private identifier list was NOT read: its classes are not proved."
    exit 0
fi

export EVO_PRIVATE_IDENTIFIER_LIST="${REAL_LIST}"
prove_private "private list"

echo "message-positive: ${PROVED} alternatives and ${PROVED_PRIVATE} private classes caught;" \
     "sign-off lines read; a missing list fails; clean message passes."
exit 0
