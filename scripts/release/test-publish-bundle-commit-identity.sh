#!/usr/bin/env bash
#
# test-publish-bundle-commit-identity.sh — prove the pointer commit
# of publish-distribution-bundle.sh carries a stated identity.
#
# The script bakes tarballs and talks to a release store before it
# commits, so its last step is cut from it and run on a fixture: a
# stand-in artefacts checkout with its own origin, set to another
# identity, under an environment set to another identity as well.
# The commit must carry the release identity when the caller states
# none, the caller's when COMMIT_USER and COMMIT_EMAIL are both set,
# and it must keep it when the push is rejected and the commit is
# written again by a rebase.
#
# Exits 0 when every assertion holds.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PUBLISH="${REPO_ROOT}/scripts/release/publish-distribution-bundle.sh"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/bundle-identity.XXXXXX")"
# shellcheck disable=SC2317,SC2329  # invoked via the EXIT trap
cleanup() { rm -rf "${WORK}"; }
trap cleanup EXIT

OUT="${WORK}/out.txt"
OK=0
FAIL=0
ok()   { OK=$((OK + 1)); echo "ok: $1"; }
fail() { FAIL=$((FAIL + 1)); echo "FAIL: $1" >&2; cat "${OUT}" >&2; }

# No ambient configuration may help or hinder.
unset GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
unset COMMIT_USER COMMIT_EMAIL
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1

IDENT="$(sed -n '/^RELEASE_COMMIT_NAME=/,/^RELEASE_COMMIT_EMAIL=/p' "${PUBLISH}")"
STEP="$(sed -n '/^log_step "Artefacts commit (pointer only)"$/,/^)$/p' "${PUBLISH}")"

# The lines are run, so they are looked at first. The identity block
# must be the two plain assignments. The step must be the last thing
# in the script, hold one commit and one push, both to the checkout
# it is given, and no command that reaches a release store: a marker
# that moved would otherwise hand this test another part of the
# script.
IDENT_SHAPE='^RELEASE_COMMIT_(NAME|EMAIL)="[^"$`\\]*"$'
: > "${OUT}"
if [[ -z "${IDENT}" || -z "${STEP}" ]]; then
    fail "the identity block or the commit step was not found between its markers"
elif [[ "$(grep -c '' <<<"${IDENT}")" -ne 2 ]] || grep -qvE "${IDENT_SHAPE}" <<<"${IDENT}"; then
    fail "the identity block is not the two plain assignments expected"
elif [[ "$(tail -n 1 "${PUBLISH}")" != ")" ]] \
    || [[ "$(grep -c -E '^[[:space:]]*git commit ' <<<"${STEP}")" -ne 1 ]] \
    || [[ "$(grep -c -E 'git push ' <<<"${STEP}")" -ne 1 ]] \
    || ! grep -qE '^[[:space:]]*until git push origin HEAD; do$' <<<"${STEP}" \
    || grep -qE '(^|[[:space:];|&(])(gh|curl|wget|ssh|scp|openssl|rm|sudo) ' <<<"${STEP}"; then
    fail "the commit step cut for this test is not the script's last step, or holds more than its commit and its push"
else
    WANT_NAME="$(eval "${IDENT}"; printf '%s' "${RELEASE_COMMIT_NAME}")"
    WANT_EMAIL="$(eval "${IDENT}"; printf '%s' "${RELEASE_COMMIT_EMAIL}")"

    # fixture — a fresh origin and an artefacts checkout of it, set
    # to another identity, with a pointer written and not yet staged.
    fixture() {
        rm -rf "${WORK}/origin.git" "${WORK}/art" "${WORK}/other"
        git init -q --bare -b main "${WORK}/origin.git"
        git clone -q "${WORK}/origin.git" "${WORK}/art" 2>/dev/null
        git -C "${WORK}/art" config user.name "Someone Else"
        git -C "${WORK}/art" config user.email "other@example.invalid"
        echo "seed" > "${WORK}/art/README.md"
        git -C "${WORK}/art" add -A
        git -C "${WORK}/art" commit -q -m "seed"
        git -C "${WORK}/art" push -q origin main
        mkdir -p "${WORK}/art/bundles/distribution"
        echo 'version = "9.9.9"' > "${WORK}/art/bundles/distribution/9.9.9.toml"
    }
    # origin_moves — somebody else pushes to origin after the clone.
    origin_moves() {
        git clone -q "${WORK}/origin.git" "${WORK}/other" 2>/dev/null
        echo "elsewhere" > "${WORK}/other/elsewhere.txt"
        git -C "${WORK}/other" add -A
        git -C "${WORK}/other" -c user.name="Third Party" -c user.email="third@example.invalid" \
            commit -q -m "another publisher"
        git -C "${WORK}/other" push -q origin main
    }
    # run_step NO_PUSH [NAME=VALUE...] — the script's lines under
    # another ambient identity, with the caller's settings added.
    run_step() {
        local no_push="$1" rc=0; shift
        (
            set -euo pipefail
            export GIT_AUTHOR_NAME="Someone Else" GIT_AUTHOR_EMAIL="other@example.invalid"
            export GIT_COMMITTER_NAME="Someone Else" GIT_COMMITTER_EMAIL="other@example.invalid"
            for kv in "$@"; do export "${kv?}"; done
            # shellcheck disable=SC2034  # read by the lines cut from the script
            ARTEFACTS_REPO="${WORK}/art" POINTER_REL="bundles/distribution/9.9.9.toml"
            # shellcheck disable=SC2034
            POINTER_PATH="${WORK}/art/bundles/distribution/9.9.9.toml" TAG="v9.9.9.9" NO_PUSH="${no_push}"
            # shellcheck disable=SC2317,SC2329  # called by the lines cut from the script
            log_step() { :; }
            # shellcheck disable=SC2317,SC2329
            log_ok() { :; }
            # shellcheck disable=SC2317,SC2329
            die() { echo "$*" >&2; exit 3; }
            eval "${IDENT}"
            eval "${STEP}"
        ) >"${OUT}" 2>&1 || rc=$?
        echo "${rc}"
    }
    head_ident() { git -C "$1" show -s --format='%an|%ae|%cn|%ce' "${2:-HEAD}" 2>/dev/null || true; }
    origin_main() { git -C "${WORK}/origin.git" rev-parse refs/heads/main; }

    fixture
    before="$(origin_main)"
    rc="$(run_step 1)"
    got="$(head_ident "${WORK}/art")"
    if [[ "${rc}" == "0" && "${got}" == "${WANT_NAME}|${WANT_EMAIL}|${WANT_NAME}|${WANT_EMAIL}" ]] \
        && [[ "$(git -C "${WORK}/art" show -s --format=%s HEAD)" == "release v9.9.9.9 distribution pointer" ]] \
        && [[ "$(origin_main)" == "${before}" ]]; then
        ok "with no identity stated, the pointer commit carries the release identity over the checkout's and the environment's"
    else
        fail "no identity stated: exit ${rc}, identity read back as '${got}'"
    fi

    fixture
    rc="$(run_step 1 "COMMIT_USER=Build Job" "COMMIT_EMAIL=build@example.invalid")"
    got="$(head_ident "${WORK}/art")"
    if [[ "${rc}" == "0" && "${got}" == "Build Job|build@example.invalid|Build Job|build@example.invalid" ]]; then
        ok "a build job that names both a user and an address gets its own identity"
    else
        fail "identity stated by the caller: exit ${rc}, identity read back as '${got}'"
    fi

    fixture
    rc="$(run_step 1 "COMMIT_USER=Build Job")"
    got="$(head_ident "${WORK}/art")"
    if [[ "${rc}" == "0" && "${got}" == "${WANT_NAME}|${WANT_EMAIL}|${WANT_NAME}|${WANT_EMAIL}" ]]; then
        ok "half a stated identity is not mixed with the other half: the release identity is used"
    else
        fail "half an identity stated: exit ${rc}, identity read back as '${got}'"
    fi

    # Origin moved after the clone: the commit is written again by the
    # rebase, then pushed. It must still carry the stated identity.
    fixture
    origin_moves
    rc="$(run_step 0)"
    got="$(head_ident "${WORK}/origin.git" refs/heads/main)"
    if [[ "${rc}" == "0" && "${got}" == "${WANT_NAME}|${WANT_EMAIL}|${WANT_NAME}|${WANT_EMAIL}" ]] \
        && [[ "$(git -C "${WORK}/origin.git" rev-list --count refs/heads/main)" == "3" ]] \
        && [[ "$(head_ident "${WORK}/origin.git" 'refs/heads/main~1')" == "Third Party|third@example.invalid|Third Party|third@example.invalid" ]]; then
        ok "a commit written again by the rebase keeps the stated identity, and the other publisher's commit is untouched"
    else
        fail "rebase onto a moved origin: exit ${rc}, identity read back as '${got}'"
    fi

    # Nothing new to commit: no commit is made under any identity.
    fixture
    git -C "${WORK}/art" add -A
    git -C "${WORK}/art" -c user.name="${WANT_NAME}" -c user.email="${WANT_EMAIL}" commit -q -m "pointer already there"
    tip="$(git -C "${WORK}/art" rev-parse HEAD)"
    rc="$(run_step 1)"
    if [[ "${rc}" == "0" && "$(git -C "${WORK}/art" rev-parse HEAD)" == "${tip}" ]]; then
        ok "a pointer that is already committed adds no commit"
    else
        fail "an unchanged pointer: exit ${rc}"
    fi
fi

echo "bundle commit identity fixture: ${OK} ok, ${FAIL} fail"
[[ ${FAIL} -eq 0 ]]
