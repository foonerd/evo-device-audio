#!/usr/bin/env bash
#
# test-check-release-commits.sh — prove check-release-commits.sh
# reads what a promote publishes besides the tree, and that promote
# uses it.
#
# Builds a throwaway repository and a stand-in private identifier
# list, and asserts that the check passes commits and a tag made
# with the release identity, and refuses, for the stated reason:
# another author, another committer, another tagger, a private
# identifier in a message, in a sign-off line, in a name, in a tag
# message, and a list that cannot be read. The matching text must
# never be printed.
#
# Then promote.sh itself: it must fix the identity before it commits,
# and run the check after the commit and before any push.
#
# Each stand-in sample is put together here, at run time, so that no
# file of this repository carries a string a stand-in class matches.
#
# Exits 0 when every assertion holds.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CHECK="${REPO_ROOT}/scripts/release/check-release-commits.sh"
PROMOTE="${REPO_ROOT}/scripts/release/promote.sh"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/release-commits.XXXXXX")"
# shellcheck disable=SC2317,SC2329  # invoked via the EXIT trap
cleanup() { rm -rf "${WORK}"; }
trap cleanup EXIT

OUT="${WORK}/out.txt"
OK=0
FAIL=0
ok()   { OK=$((OK + 1)); echo "ok: $1"; }
fail() { FAIL=$((FAIL + 1)); echo "FAIL: $1" >&2; cat "${OUT}" >&2; }

NAME="Release Identity"
EMAIL="release@example.invalid"
SAMPLE="zz-standin-$((3 + 4))"
LIST="${WORK}/list.tsv"
printf '%s\t%s\t%s\n' "Stand-in class" 'zz-standin-[0-9]+' "${SAMPLE}" > "${LIST}"
export EVO_PRIVATE_IDENTIFIER_LIST="${LIST}"

# No ambient identity may help or hinder: every commit names its own.
unset GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1

R="${WORK}/repo"
git init -q -b main "${R}"

# commit AUTHOR_NAME AUTHOR_EMAIL COMMITTER_NAME COMMITTER_EMAIL MESSAGE
commit() {
    GIT_AUTHOR_NAME="$1" GIT_AUTHOR_EMAIL="$2" \
        GIT_COMMITTER_NAME="$3" GIT_COMMITTER_EMAIL="$4" \
        git -C "${R}" commit -q --allow-empty -m "$5"
}
# tag NAME EMAIL TAG MESSAGE
tag() {
    GIT_COMMITTER_NAME="$1" GIT_COMMITTER_EMAIL="$2" \
        git -C "${R}" tag -a "$3" -m "$4"
}
good() { commit "${NAME}" "${EMAIL}" "${NAME}" "${EMAIL}" "$1"; }

run_check() {
    bash "${CHECK}" --repo "${R}" --name "${NAME}" --email "${EMAIL}" "$@" >"${OUT}" 2>&1
}
# expect_pass WHAT ARGS...
expect_pass() {
    local what="$1"; shift
    if run_check "$@"; then ok "${what}"; else fail "${what}: expected a pass"; fi
}
# expect_refusal WHAT REASON ARGS...
expect_refusal() {
    local what="$1" reason="$2"; shift 2
    if run_check "$@"; then
        fail "${what}: expected a refusal, got a pass"
    elif ! grep -Fq -- "${reason}" "${OUT}"; then
        fail "${what}: refused, but not for that reason (${reason})"
    elif grep -Fq -- "${SAMPLE}" "${OUT}"; then
        fail "${what}: the matching text was printed"
    else
        ok "${what}"
    fi
}

good "base"
BASE="$(git -C "${R}" rev-parse HEAD)"

# --- the clean case -------------------------------------------------
good "release v9.9.9.9"
tag "${NAME}" "${EMAIL}" v9.9.9.9 "release v9.9.9.9"
expect_pass "commit and annotated tag with the release identity" \
    --range "${BASE}..HEAD" --tag v9.9.9.9
if grep -Fq "1 commits in" "${OUT}" && grep -Fq "annotated tag read" "${OUT}"; then
    ok "the verdict says what was read"
else
    fail "the verdict does not say what was read"
fi
git -C "${R}" tag v9.9.9.8
expect_pass "a lightweight tag" --range "${BASE}..HEAD" --tag v9.9.9.8
expect_pass "an empty range, tag still read" --range "HEAD..HEAD" --tag v9.9.9.9
if grep -Fq "0 commits in" "${OUT}"; then
    ok "an empty range is reported as empty"
else
    fail "an empty range is not reported as empty"
fi

# --- identity -------------------------------------------------------
CLEAN="$(git -C "${R}" rev-parse HEAD)"
commit "Someone Else" "${EMAIL}" "${NAME}" "${EMAIL}" "another author name"
expect_refusal "another author name" "the author is not the release identity" --range "${CLEAN}..HEAD"
git -C "${R}" reset -q --hard "${CLEAN}"
commit "${NAME}" "other@example.invalid" "${NAME}" "${EMAIL}" "another author address"
expect_refusal "another author address" "the author is not the release identity" --range "${CLEAN}..HEAD"
git -C "${R}" reset -q --hard "${CLEAN}"
commit "${NAME}" "${EMAIL}" "Someone Else" "other@example.invalid" "another committer"
expect_refusal "another committer" "the committer is not the release identity" --range "${CLEAN}..HEAD"
git -C "${R}" reset -q --hard "${CLEAN}"

# A bad commit below the tip is found too.
commit "Someone Else" "other@example.invalid" "${NAME}" "${EMAIL}" "below the tip"
good "tip"
expect_refusal "another author below the tip of the range" \
    "the author is not the release identity" --range "${CLEAN}..HEAD"
git -C "${R}" reset -q --hard "${CLEAN}"

tag "Someone Else" "other@example.invalid" v9.9.9.7 "release"
expect_refusal "another tagger" "the tagger is not the release identity" \
    --range "${BASE}..HEAD" --tag v9.9.9.7
expect_refusal "a tag that does not exist" "does not exist" \
    --range "${BASE}..HEAD" --tag v0.0.0.1

# --- private identifiers --------------------------------------------
good "mentions ${SAMPLE} in the subject"
expect_refusal "a private identifier in a subject" \
    "the message carries a private identifier (Stand-in class)" --range "${CLEAN}..HEAD"
git -C "${R}" reset -q --hard "${CLEAN}"
good "release

Signed-off-by: ${SAMPLE} <${EMAIL}>"
expect_refusal "a private identifier in a sign-off line" \
    "the message carries a private identifier (Stand-in class)" --range "${CLEAN}..HEAD"
git -C "${R}" reset -q --hard "${CLEAN}"
commit "${SAMPLE}" "${EMAIL}" "${NAME}" "${EMAIL}" "private author name"
expect_refusal "a private identifier as the author's name" \
    "the author or committer carries a private identifier (Stand-in class)" --range "${CLEAN}..HEAD"
git -C "${R}" reset -q --hard "${CLEAN}"
commit "${NAME}" "${EMAIL}" "${NAME}" "${SAMPLE}@example.invalid" "private committer address"
expect_refusal "a private identifier in the committer's address" \
    "the author or committer carries a private identifier (Stand-in class)" --range "${CLEAN}..HEAD"
git -C "${R}" reset -q --hard "${CLEAN}"
tag "${NAME}" "${EMAIL}" v9.9.9.6 "cut on ${SAMPLE}"
expect_refusal "a private identifier in a tag message" \
    "tag v9.9.9.6: the message carries a private identifier (Stand-in class)" \
    --range "${BASE}..HEAD" --tag v9.9.9.6
tag "${SAMPLE}" "${EMAIL}" v9.9.9.5 "release"
expect_refusal "a private identifier as the tagger's name" \
    "tag v9.9.9.5: the tagger carries a private identifier (Stand-in class)" \
    --range "${BASE}..HEAD" --tag v9.9.9.5

# --- the list -------------------------------------------------------
if env -u EVO_PRIVATE_IDENTIFIER_LIST bash "${CHECK}" --repo "${R}" --name "${NAME}" \
    --email "${EMAIL}" --range "${BASE}..HEAD" >"${OUT}" 2>&1; then
    fail "no list named: expected a refusal, got a pass"
elif grep -Fq "the private identifier list could not be read" "${OUT}"; then
    ok "no list named: refused"
else
    fail "no list named: refused, but not for that reason"
fi
rc=0
bash "${CHECK}" --repo "${R}" --range "${BASE}..HEAD" >"${OUT}" 2>&1 || rc=$?
if [[ ${rc} -eq 2 ]]; then ok "no identity given: usage error"; else fail "no identity given: expected exit 2, got ${rc}"; fi
rc=0
bash "${CHECK}" --repo "${R}" --name "${NAME}" --email "${EMAIL}" --range "no-such-ref..HEAD" >"${OUT}" 2>&1 || rc=$?
if [[ ${rc} -eq 1 ]] && grep -Fq "names no commit" "${OUT}"; then
    ok "a range end that names no commit: refused"
else
    fail "a range end that names no commit: expected a refusal, got exit ${rc}"
fi

# --- promote.sh uses it ---------------------------------------------
# Promote's own lines, cut from the script and run on a fixture: the
# block that fixes the identity, and the step that commits, tags and
# checks, up to the push. The public checkout and the environment
# are both set to another identity; the release identity must win.
IDENT="$(sed -n '/^RELEASE_COMMIT_NAME=/,/^export GIT_COMMITTER_EMAIL=/p' "${PROMOTE}")"
# shellcheck disable=SC2016  # a sed address, not a shell expansion
STEP="$(sed -n '/^log_step "Step 8\/8: Applying staging to public main"$/,/^log_step "Pushing public main + tag \${TAG}"$/p' "${PROMOTE}" | sed '$d')"
# The lines are run, so they are looked at first. The identity block
# must be the two assignments and the four exports and nothing else,
# and the step must hold no push and no release command: a marker
# that moved would otherwise hand this test the rest of the script.
IDENT_SHAPE='^(RELEASE_COMMIT_(NAME|EMAIL)="[^"$`\\]*"|export GIT_(AUTHOR|COMMITTER)_(NAME|EMAIL)="\$\{RELEASE_COMMIT_(NAME|EMAIL)\}")$'
if [[ -z "${IDENT}" || -z "${STEP}" ]] || ! grep -Fq 'git commit' <<<"${STEP}" \
    || ! grep -Fq 'check-release-commits.sh' <<<"${STEP}"; then
    : > "${OUT}"
    fail "promote.sh: the identity block or the commit step was not found between its markers"
elif [[ "$(grep -c '' <<<"${IDENT}")" -ne 6 ]] || grep -qvE "${IDENT_SHAPE}" <<<"${IDENT}"; then
    : > "${OUT}"
    fail "promote.sh: the identity block is not the two assignments and four exports expected"
elif grep -qE '^[[:space:]]*(git( -C [^ ]+)? push|gh release) ' <<<"${STEP}"; then
    : > "${OUT}"
    fail "promote.sh: the commit step cut for this test holds a push or a release command"
else
    WANT_NAME="$(eval "${IDENT}"; printf '%s' "${RELEASE_COMMIT_NAME}")"
    WANT_EMAIL="$(eval "${IDENT}"; printf '%s' "${RELEASE_COMMIT_EMAIL}")"

    # run_step TAG — a fresh fixture, then promote's lines with --no-push.
    run_step() {
        local tag="$1" rc=0
        rm -rf "${WORK}/origin.git" "${WORK}/public" "${WORK}/stage"
        git init -q --bare -b main "${WORK}/origin.git"
        git clone -q "${WORK}/origin.git" "${WORK}/public" 2>/dev/null
        git -C "${WORK}/public" config user.name "Someone Else"
        git -C "${WORK}/public" config user.email "other@example.invalid"
        echo "previous" > "${WORK}/public/file.txt"
        git -C "${WORK}/public" add -A
        git -C "${WORK}/public" commit -q -m "release v9.9.9.8"
        git -C "${WORK}/public" tag v9.9.9.8
        git -C "${WORK}/public" push -q origin main v9.9.9.8
        mkdir -p "${WORK}/stage"
        echo "next" > "${WORK}/stage/file.txt"
        (
            cd "${WORK}"
            set -euo pipefail
            export GIT_AUTHOR_NAME="Someone Else" GIT_AUTHOR_EMAIL="other@example.invalid"
            export GIT_COMMITTER_NAME="Someone Else" GIT_COMMITTER_EMAIL="other@example.invalid"
            # shellcheck disable=SC2034  # read by the lines cut from promote.sh
            PUBLIC_REPO="${WORK}/public" STAGE_DIR="${WORK}/stage" ENG_REPO_ROOT="${REPO_ROOT}"
            # shellcheck disable=SC2034
            PREV_TAG="v9.9.9.8" TAG="${tag}" ALLOW_RETAG=0 NO_PUSH=1 MOVE_ENG_TAG=0
            # shellcheck source=scripts/release/promote-tag-guard.sh
            source "${REPO_ROOT}/scripts/release/promote-tag-guard.sh"
            # shellcheck disable=SC2317,SC2329  # called by the lines cut from promote.sh
            log_step() { :; }
            # shellcheck disable=SC2317,SC2329
            log_error() { echo "$*" >&2; }
            # shellcheck disable=SC2317,SC2329
            write_promote_report() { :; }
            eval "${IDENT}"
            eval "${STEP}"
            echo "the step ran past its no-push exit"
            exit 9
        ) >"${OUT}" 2>&1 || rc=$?
        echo "${rc}"
    }

    rc="$(run_step v9.9.9.9)"
    got="$(git -C "${WORK}/public" show -s --format='%an|%ae|%cn|%ce' HEAD 2>/dev/null || true)"
    if [[ "${rc}" == "0" && "${got}" == "${WANT_NAME}|${WANT_EMAIL}|${WANT_NAME}|${WANT_EMAIL}" ]] \
        && [[ "$(git -C "${WORK}/public" show -s --format=%s HEAD)" == "release v9.9.9.9" ]] \
        && git -C "${WORK}/public" rev-parse --verify --quiet refs/tags/v9.9.9.9 >/dev/null \
        && grep -Fq "release-commit check: clean (1 commits in refs/remotes/origin/main..HEAD" "${OUT}"; then
        ok "promote's commit carries the release identity over the checkout's and the environment's, and was checked"
    else
        fail "promote's commit step: exit ${rc}, identity read back as '${got}'"
    fi

    # A refusal stops the step before its no-push exit, and so before
    # the push that follows it in the script.
    rc="$(run_step "v9.9.9.9-${SAMPLE}")"
    if [[ "${rc}" == "4" ]] && grep -Fq "nothing was pushed" "${OUT}" \
        && grep -Fq "the name carries a private identifier" "${OUT}"; then
        ok "a refused check stops promote before its no-push exit and its push"
    else
        fail "a refused check did not stop promote: exit ${rc}"
    fi
fi

echo "release-commit check fixture: ${OK} ok, ${FAIL} fail"
[[ ${FAIL} -eq 0 ]]
