#!/usr/bin/env bash
#
# test-promote-leak-step.sh — the promote's leak step reads its
# staging tree.
#
# promote.sh extracts the tag into a staging directory with git
# archive. That directory is not a git checkout. This test cuts the
# leak step out of promote.sh and runs it as it stands against a
# staging tree made the same way, so what is exercised is the step
# that ships, not a restatement of it. Asserted:
#
#   - a file planted in the staging tree fails the step, and the
#     report names the file;
#   - the same tree without the plant passes;
#   - a staging tree with nothing in it fails;
#   - the scanner is the eng checkout's, not the staging tree's own
#     copy: a staging copy that always says "clean" changes nothing;
#   - a file that carries nothing but a private identifier fails the
#     step, and without the private identifier list the step fails
#     on a clean tree.
#
# The journal-voice plant is the positive control's own, read out of
# that script. The private identifier list is a stand-in made here,
# so the test needs no private file and names no private string.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PROMOTE="${REPO_ROOT}/scripts/release/promote.sh"
CONTROL="${REPO_ROOT}/scripts/preflight/check-public-leaks-positive.sh"

fails=0
ok()   { printf '  ok   %s\n' "$1"; }
bad()  { printf '  FAIL %s\n' "$1"; fails=$((fails + 1)); }

STEP="$(awk '
    /^# 4\. Leak grep on staging tree$/ { on = 1 }
    /^# 5\. fmt \+ clippy \+ test on staging tree$/ { on = 0 }
    on' "${PROMOTE}")"
if [[ -z "${STEP}" ]]; then
    echo "FAIL: the leak step was not found in ${PROMOTE} (section markers 4 and 5)"
    exit 1
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/promote-leak-step.XXXXXX")"
trap 'rm -rf "${WORK}"' EXIT

awk '/<<.EOF.$/ { on = 1; next } on && /^EOF$/ { exit } on' "${CONTROL}" > "${WORK}/plant"
if [[ ! -s "${WORK}/plant" ]]; then
    echo "FAIL: no plant could be read out of ${CONTROL}"
    exit 1
fi

# Put together at run time: the staging trees below are this
# repository's own tree, and no file of it may carry a string the
# stand-in class matches.
STANDIN_SAMPLE="zz-standin-$((3 + 4))"
printf '%s\t%s\t%s\n' "Stand-in class" 'zz-standin-[0-9]+' "${STANDIN_SAMPLE}" \
    > "${WORK}/standin-list.tsv"
export EVO_PRIVATE_IDENTIFIER_LIST="${WORK}/standin-list.tsv"

new_stage() {  # dir
    mkdir -p "$1"
    git -C "${REPO_ROOT}" archive --format=tar HEAD | tar -xf - -C "$1"
}

# Run the step exactly as promote.sh holds it. Prints nothing; the
# step's output is in $2. Returns the step's exit code.
run_step() {  # stage-dir out-file
    (
        set -euo pipefail
        # shellcheck disable=SC2034  # read by the evaluated step
        ENG_REPO_ROOT="${REPO_ROOT}"
        # shellcheck disable=SC2034
        STAGE_DIR="$1"
        # shellcheck disable=SC2329  # called by the evaluated step
        log_step()  { :; }
        # shellcheck disable=SC2329
        log_warn()  { :; }
        # shellcheck disable=SC2329
        log_error() { printf '%s\n' "$*" >&2; }
        eval "${STEP}"
    ) > "$2" 2>&1
}

echo "1. a file planted in the staging tree fails the step"
new_stage "${WORK}/planted"
mkdir -p "${WORK}/planted/docs/deep"
cp "${WORK}/plant" "${WORK}/planted/docs/deep/PLANTED.md"
if run_step "${WORK}/planted" "${WORK}/planted.out"; then
    bad "the step passed a staging tree that holds a planted file"
else
    ok "the step failed"
fi
if grep -q -F 'docs/deep/PLANTED.md' "${WORK}/planted.out"; then ok "the report names the planted file"; else bad "the report does not name the planted file"; fi

echo "2. the same tree without the plant passes"
new_stage "${WORK}/clean"
if run_step "${WORK}/clean" "${WORK}/clean.out"; then ok "the step passed"; else bad "the step failed a clean staging tree"; fi
if grep -q -E 'clean \([0-9]+ files under ' "${WORK}/clean.out"; then
    ok "it reports how many files it read"
else
    bad "it does not report a count of files read"
fi

echo "3. a staging tree with nothing in it fails"
mkdir -p "${WORK}/empty"
if run_step "${WORK}/empty" "${WORK}/empty.out"; then bad "the step passed an empty staging tree"; else ok "the step failed"; fi

echo "4. the staging tree's own copy of the scanner is not what runs"
new_stage "${WORK}/rigged"
cp "${WORK}/plant" "${WORK}/rigged/PLANTED.md"
printf '#!/usr/bin/env bash\necho "public-leak check: clean (rigged)."\nexit 0\n' \
    > "${WORK}/rigged/scripts/preflight/check-public-leaks.sh"
printf '#!/usr/bin/env bash\nexit 0\n' \
    > "${WORK}/rigged/scripts/preflight/check-public-leaks-positive.sh"
if run_step "${WORK}/rigged" "${WORK}/rigged.out"; then
    bad "a staging copy that always says clean let a planted file through"
else
    ok "the step failed"
fi
if grep -q -F 'rigged' "${WORK}/rigged.out"; then bad "the staging tree's own scanner was run"; else ok "the staging tree's scanner was not run"; fi

echo "5. a file that carries only a private identifier fails the step"
new_stage "${WORK}/private"
printf 'reachable at %s\n' "${STANDIN_SAMPLE}" > "${WORK}/private/docs/PRIVATE.md"
if run_step "${WORK}/private" "${WORK}/private.out"; then
    bad "the step passed a staging tree that holds a private identifier"
else
    ok "the step failed"
fi
if grep -q -F 'docs/PRIVATE.md' "${WORK}/private.out"; then ok "the report names the file"; else bad "the report does not name the file"; fi

echo "6. without the private identifier list the step fails on a clean tree"
if ( unset EVO_PRIVATE_IDENTIFIER_LIST; run_step "${WORK}/clean" "${WORK}/nolist.out" ); then
    bad "the step passed with no private identifier list"
else
    ok "the step failed"
fi

echo
if [[ "${fails}" -eq 0 ]]; then echo "promote leak step: PASS"; exit 0; fi
echo "promote leak step: ${fails} FAILURE(S)"; exit 1
