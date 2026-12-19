#!/usr/bin/env bash
#
# check-public-leaks-positive.sh — prove the public-leak gate fires.
#
# A clean run of check-public-leaks.sh is not evidence. This fixture
# plants every class the gate reads and asserts each one is reported
# under its own heading:
#
#   - the journal-voice classes, whose list is read out of the gate
#     itself, so a class added without a plant fails here rather
#     than passing unproven;
#   - the private classes, whose samples are read from the private
#     identifier list, so nothing private is written in this file.
#
# Both ways the gate reads are proved: the committed paths of a git
# checkout, and a plain directory read from the file system
# (--tree), which is how the promote scans its staging tree. In
# each: the planted tree is caught class by class, a private sample
# inside a guard-family file is caught, a planted path name is
# caught, the unplanted tree is clean, and a tree with nothing to
# scan fails.
#
# The handling of the list is proved with a stand-in list made here:
# a missing, unreadable or malformed list fails the gate, a class
# meant for another repository does not fire, and
# --public-classes-only says in its verdict that the private classes
# were not read.
#
# Usage:
#   check-public-leaks-positive.sh [--public-classes-only]
#
# Without the flag the private identifier list is required and each
# of its classes is proved. With it, only the stand-in list is used:
# the mechanism is proved, the private classes are not.
#
# Plants live in throwaway directories; the working tree is not
# touched. Exits 0 only when all of that holds.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PREFLIGHT="${REPO_ROOT}/scripts/preflight"
GATE="${PREFLIGHT}/check-public-leaks.sh"
LIB="${PREFLIGHT}/private-identifiers.sh"
if [[ ! -x "${GATE}" || ! -f "${LIB}" ]]; then
    echo "positive-control: gate or list reader missing under ${PREFLIGHT}" >&2
    exit 1
fi

PUBLIC_ONLY=0
case "${1:-}" in
    "") ;;
    --public-classes-only) PUBLIC_ONLY=1 ;;
    *)
        echo "usage: check-public-leaks-positive.sh [--public-classes-only]" >&2
        exit 2
        ;;
esac

# shellcheck source=scripts/preflight/private-identifiers.sh
source "${LIB}"

GATE_REPO="$(sed -n 's/^GATE_REPO="\(.*\)"$/\1/p' "${GATE}")"
if [[ -z "${GATE_REPO}" ]]; then
    echo "positive-control: the gate names no repository (GATE_REPO)." >&2
    exit 1
fi

REAL_LIST="${EVO_PRIVATE_IDENTIFIER_LIST:-}"
if [[ ${PUBLIC_ONLY} -eq 0 && -z "${REAL_LIST}" ]]; then
    echo "positive-control: EVO_PRIVATE_IDENTIFIER_LIST is not set." >&2
    echo "The private classes cannot be proved without the list." >&2
    echo "--public-classes-only proves the mechanism with a stand-in list." >&2
    exit 1
fi

WORKDIR="$(mktemp -d "${TMPDIR:-/tmp}/leak-positive.XXXXXX")"
# shellcheck disable=SC2329  # run by the trap
cleanup() { rm -rf "${WORKDIR}"; }
trap cleanup EXIT

fail() {
    echo "positive-control: $1" >&2
    if [[ -n "${2:-}" && -f "$2" ]]; then
        cat "$2" >&2
    fi
    exit 1
}

# The journal-voice class list is read out of the gate itself rather
# than restated here. A class added to the gate without a plant below
# therefore fails this control instead of passing unproven — which is
# the whole point: a clean gate run may only be read as evidence for
# classes that have been shown able to fire.
mapfile -t CLASSES < <(
    grep -oE '^scan_pattern "[^"]+"' "${GATE}" \
        | sed 's/^scan_pattern "//; s/"$//'
)
if [[ ${#CLASSES[@]} -eq 0 ]]; then
    fail "no journal-voice classes found in ${GATE}."
fi

# One trigger per journal-voice class.
JOURNAL_PLANT="${WORKDIR}/journal-plant.txt"
cat > "${JOURNAL_PLANT}" <<'EOF'
decision record ADR-0161
document SESSION_LOG and RISKS and GAPS
release narrative closure-debt
buildout Phase 2.1
parked decision PD-017
risk register R-042
ruling Owner 2026-01-02
role Engineering Authority
scope narrative first cut
EOF

# The stand-in list: one plain class, one limited to this repository
# and another, one limited to a repository that is not this one.
# Each sample is put together here, at run time, so that no file of
# this repository carries a string a stand-in class matches: a test
# that reads the repository's own tree with a stand-in list must
# find it clean.
STANDIN_LIST="${WORKDIR}/standin-list.tsv"
STANDIN_SAMPLE="zz-standin-$((3 + 4))"
HERE_SAMPLE="yy-standin-$((3 + 4))"
ELSEWHERE_SAMPLE="xx-standin-$((3 + 4))"
{
    printf '# stand-in list of the positive control\n\n'
    printf '%s\t%s\t%s\n' \
        "Stand-in class" 'zz-standin-[0-9]+' "${STANDIN_SAMPLE}"
    printf '%s\t%s\t%s\t%s\n' \
        "Stand-in class limited to this repository" \
        'yy-standin-[0-9]+' "${HERE_SAMPLE}" \
        "only=another-repository,${GATE_REPO}"
    printf '%s\t%s\t%s\t%s\n' \
        "Stand-in class limited to another repository" \
        'xx-standin-[0-9]+' "${ELSEWHERE_SAMPLE}" \
        'only=another-repository'
} > "${STANDIN_LIST}"

new_checkout() {
    local dir="$1"
    mkdir -p "${dir}/scripts/preflight"
    git -C "${dir}" init -q
    git -C "${dir}" config user.email "leak-positive@example.test"
    git -C "${dir}" config user.name "leak-positive"
    cp "${GATE}" "${dir}/scripts/preflight/check-public-leaks.sh"
    cp "${LIB}" "${dir}/scripts/preflight/private-identifiers.sh"
}

# prove ROUND — every class of the list named in
# EVO_PRIVATE_IDENTIFIER_LIST, and every journal-voice class, in a
# checkout and in a plain tree.
PROVED_PRIVATE=0
prove() {
    local round="$1"
    local repo="${WORKDIR}/${round}/repo" tree="${WORKDIR}/${round}/tree"
    local out="${WORKDIR}/${round}/out"
    local class guard name_plant
    local -a labels samples

    if ! load_private_identifiers "${GATE_REPO}" 2>"${WORKDIR}/load.err"; then
        fail "${round}: the list cannot be read." "${WORKDIR}/load.err"
    fi
    labels=("${PRIVATE_LABELS[@]}")
    samples=("${PRIVATE_SAMPLES[@]}")
    mkdir -p "${out}"

    # ----------------------------- a git checkout --------------------
    new_checkout "${repo}"
    local gate="${repo}/scripts/preflight/check-public-leaks.sh"
    git -C "${repo}" add scripts/preflight/check-public-leaks.sh
    git -C "${repo}" commit -qm "seed"

    # Only a guard-family file is committed: nothing to scan must fail.
    if bash "${gate}" >"${out}/empty" 2>&1; then
        fail "${round}: a checkout with nothing to scan PASSED — gate is blind." "${out}/empty"
    fi
    printf 'An innocuous file, so the unplanted tree has something to scan.\n' \
        > "${repo}/README.md"
    git -C "${repo}" add README.md scripts/preflight/private-identifiers.sh
    git -C "${repo}" commit -qm "seed a scannable file"
    if ! bash "${gate}" >"${out}/seeded" 2>&1; then
        fail "${round}: the unplanted checkout FAILED." "${out}/seeded"
    fi

    { cat "${JOURNAL_PLANT}"; printf '%s\n' "${samples[@]}"; } > "${repo}/NOTES.md"
    git -C "${repo}" add NOTES.md
    git -C "${repo}" commit -qm "plant"
    if bash "${gate}" >"${out}/planted" 2>&1; then
        fail "${round}: planted checkout was CLEAN — gate is blind." "${out}/planted"
    fi
    # Assert on the heading the gate prints for each class, not on the
    # planted text. A text can appear in the output because some other
    # class matched the same line; only the heading proves that this
    # class's own pattern fired.
    for class in "${CLASSES[@]}" "${labels[@]}"; do
        if ! grep -Fq "=== ${class} ===" "${out}/planted"; then
            fail "${round}: class not proved in a checkout: ${class}" "${out}/planted"
        fi
    done

    cp "${repo}/NOTES.md" "${WORKDIR}/${round}/planted-notes.keep"
    git -C "${repo}" rm -q NOTES.md
    git -C "${repo}" commit -qm "unplant"
    if ! bash "${gate}" >"${out}/clean" 2>&1; then
        fail "${round}: unplanted checkout still FAIL." "${out}/clean"
    fi

    # A private sample inside a guard-family file must be caught: the
    # guards are exempt from the journal-voice classes only.
    guard="scripts/preflight/check-commit-message.sh"
    printf '# %s\n' "${samples[0]}" > "${repo}/${guard}"
    git -C "${repo}" add "${guard}"
    git -C "${repo}" commit -qm "plant inside a guard"
    if bash "${gate}" >"${out}/guard" 2>&1; then
        fail "${round}: a private sample inside a guard file was CLEAN." "${out}/guard"
    fi
    if ! grep -Fq "${guard}:" "${out}/guard"; then
        fail "${round}: the guard file carrying the sample was not named." "${out}/guard"
    fi
    git -C "${repo}" rm -q "${guard}"
    git -C "${repo}" commit -qm "unplant the guard"

    # A path name alone, with clean contents, must be caught. The name
    # is a line of the plant taken as it stands (the first one that
    # can be a file name), so no pattern is restated here.
    name_plant="$(grep -m1 -E '^[^/]*[^/[:space:]][^/]*$' \
        "${WORKDIR}/${round}/planted-notes.keep" || true)"
    if [[ -z "${name_plant}" || ${#name_plant} -gt 200 ]]; then
        fail "${round}: no line of the plant can serve as a file name."
    fi
    printf 'clean contents\n' > "${repo}/${name_plant}"
    git -C "${repo}" add -- "${name_plant}"
    git -C "${repo}" commit -qm "plant a path name"
    if bash "${gate}" >"${out}/name" 2>&1; then
        fail "${round}: a planted path name was CLEAN — path names are not read." "${out}/name"
    fi
    if ! grep -Fq "(path name) " "${out}/name"; then
        fail "${round}: the planted path name was not reported as a path name." "${out}/name"
    fi

    # ----------------------------- a plain tree -----------------------
    mkdir -p "${tree}/scripts/preflight" "${tree}/docs/deep"
    cp "${GATE}" "${tree}/scripts/preflight/check-public-leaks.sh"
    if bash "${GATE}" --tree "${tree}" >"${out}/tree-empty" 2>&1; then
        fail "${round}: --tree with nothing to scan PASSED — gate is blind." "${out}/tree-empty"
    fi

    printf 'An innocuous file.\n' > "${tree}/README.md"
    cp "${WORKDIR}/${round}/planted-notes.keep" "${tree}/docs/deep/NOTES.md"
    if bash "${GATE}" --tree "${tree}" >"${out}/tree-planted" 2>&1; then
        fail "${round}: --tree on a planted tree was CLEAN — gate is blind." "${out}/tree-planted"
    fi
    for class in "${CLASSES[@]}" "${labels[@]}"; do
        if ! grep -Fq "=== ${class} ===" "${out}/tree-planted"; then
            fail "${round}: class not proved with --tree: ${class}" "${out}/tree-planted"
        fi
    done
    rm -f "${tree}/docs/deep/NOTES.md"

    printf '# %s\n' "${samples[0]}" > "${tree}/${guard}"
    if bash "${GATE}" --tree "${tree}" >"${out}/tree-guard" 2>&1; then
        fail "${round}: --tree: a private sample inside a guard file was CLEAN." "${out}/tree-guard"
    fi
    rm -f "${tree:?}/${guard}"

    if ! bash "${GATE}" --tree "${tree}" >"${out}/tree-clean" 2>&1; then
        fail "${round}: --tree on the unplanted tree still FAIL." "${out}/tree-clean"
    fi
    PROVED_PRIVATE=${#labels[@]}
}

# ------------------------------------------------------------------
# Round one: the stand-in list. Always run.
# ------------------------------------------------------------------
export EVO_PRIVATE_IDENTIFIER_LIST="${STANDIN_LIST}"
prove "standin"
if [[ ${PROVED_PRIVATE} -ne 2 ]]; then
    fail "the stand-in list should give two classes here, gave ${PROVED_PRIVATE}."
fi

# How the gate treats the list itself, on a clean plain tree.
LISTS="${WORKDIR}/lists"
PLAIN="${WORKDIR}/list-handling"
mkdir -p "${LISTS}" "${PLAIN}"
printf 'An innocuous file.\n' > "${PLAIN}/README.md"

# A class limited to another repository must not fire here.
printf '%s\n' "${ELSEWHERE_SAMPLE}" > "${PLAIN}/elsewhere.txt"
if ! bash "${GATE}" --tree "${PLAIN}" >"${LISTS}/elsewhere.out" 2>&1; then
    fail "a class limited to another repository fired here." "${LISTS}/elsewhere.out"
fi
rm -f "${PLAIN}/elsewhere.txt"

# No list, and no flag saying the list cannot exist: fail.
if env -u EVO_PRIVATE_IDENTIFIER_LIST bash "${GATE}" --tree "${PLAIN}" \
    >"${LISTS}/unset.out" 2>&1; then
    fail "the gate PASSED with no private identifier list." "${LISTS}/unset.out"
fi

# With the flag it passes, and says what it did not read.
printf '%s\n' "${STANDIN_SAMPLE}" > "${PLAIN}/planted.txt"
if ! env -u EVO_PRIVATE_IDENTIFIER_LIST bash "${GATE}" --tree "${PLAIN}" \
    --public-classes-only >"${LISTS}/public.out" 2>&1; then
    fail "--public-classes-only FAILED on a tree with no journal voice." "${LISTS}/public.out"
fi
if ! grep -Fq "private identifier list not read" "${LISTS}/public.out"; then
    fail "--public-classes-only passed without saying the list was not read." "${LISTS}/public.out"
fi
rm -f "${PLAIN}/planted.txt"

# A list that cannot be trusted fails the gate, whatever the tree,
# and for its own reason: the reason is asserted, so that a list
# failing for some other cause cannot stand in for the check.
broken_list() {
    local what="$1" file="${LISTS}/$2" reason="$3"
    if EVO_PRIVATE_IDENTIFIER_LIST="${file}" bash "${GATE}" --tree "${PLAIN}" \
        >"${LISTS}/$2.out" 2>&1; then
        fail "the gate PASSED with ${what}." "${LISTS}/$2.out"
    fi
    if ! grep -Fq -- "${reason}" "${LISTS}/$2.out"; then
        fail "the gate failed with ${what}, but not for that reason." "${LISTS}/$2.out"
    fi
}
broken_list "a list file that does not exist" "absent.tsv" "cannot be read"
: > "${LISTS}/empty.tsv"
broken_list "an empty list" "empty.tsv" "no class applies"
printf '# only a comment\n' > "${LISTS}/comment.tsv"
broken_list "a list that names no class" "comment.tsv" "no class applies"
printf '%s\t%s\n' "Two fields" 'zz-[0-9]+' > "${LISTS}/two-fields.tsv"
broken_list "a line of two fields" "two-fields.tsv" "is not label, expression, sample"
printf '%s\t%s\t%s\n' "Sample not matched" 'zz-[0-9]+' 'zz-none' > "${LISTS}/sample.tsv"
broken_list "a sample its own expression does not match" "sample.tsv" \
    "not matched by its own expression"
printf '%s\t%s\t%s\n' "Invalid expression" 'zz-([0-9]+' 'zz-1' > "${LISTS}/invalid.tsv"
broken_list "an invalid expression" "invalid.tsv" "the expression is not valid"
printf '%s\t%s\t%s\n' "Matches everything" 'z*' 'zz' > "${LISTS}/everything.tsv"
broken_list "an expression that matches an empty line" "everything.tsv" \
    "matches an empty line"
printf '%s\t%s\t%s\t%s\n' "Bad fourth field" 'zz-[0-9]+' 'zz-1' 'repo=x' > "${LISTS}/fourth.tsv"
broken_list "a fourth field that is not only=NAME" "fourth.tsv" "is not only=NAME"
printf '%s\t%s\t%s\t%s\n' "Elsewhere only" 'zz-[0-9]+' 'zz-1' 'only=another-repository' \
    > "${LISTS}/none-applies.tsv"
broken_list "a list of which no class applies here" "none-applies.tsv" "no class applies"

# ------------------------------------------------------------------
# Round two: the private identifier list itself.
# ------------------------------------------------------------------
if [[ ${PUBLIC_ONLY} -eq 1 ]]; then
    echo "positive-control: ${#CLASSES[@]} journal-voice classes and the stand-in list caught" \
         "in a checkout and in a plain tree; guard files are read for private classes;" \
         "path names read; nothing-to-scan fails; a missing or broken list fails." \
         "The private identifier list was NOT read: its classes are not proved."
    exit 0
fi

export EVO_PRIVATE_IDENTIFIER_LIST="${REAL_LIST}"
prove "private"

echo "positive-control: ${#CLASSES[@]} journal-voice classes and ${PROVED_PRIVATE} private classes" \
     "caught in a checkout and in a plain tree; guard files are read for private classes;" \
     "path names read; nothing-to-scan fails; a missing or broken list fails; unplanted trees clean."
exit 0
