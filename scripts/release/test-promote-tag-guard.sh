#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
# test-promote-tag-guard.sh — what an existing public tag means to promote.sh.
#
# The decision is promote_public_tag_state (promote-tag-guard.sh). When
# the public checkout is a linked worktree of the eng repository, the
# tag the eng side minted at HEAD is the same ref: promote moves it
# onto the squash commit. A tag on any other commit, a tag already on
# the public HEAD, and a tag in a separate public repository are all
# published tags and still refuse without --allow-retag.
#
# Part 1 calls the function on fixture repositories. Part 2 runs
# promote.sh --dry-run on the same fixtures. The fixtures have no
# Cargo.toml, so a run that passes the tag guard stops at the first
# staging step (exit 4) before anything is mutated; a refusal is
# exit 3 with the tag message.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PROMOTE="${ROOT}/scripts/release/promote.sh"
GUARD="${ROOT}/scripts/release/promote-tag-guard.sh"

fail() { printf 'test-promote-tag-guard FAIL: %s\n' "$*" >&2; exit 1; }
pass() { printf 'test-promote-tag-guard OK: %s\n' "$*" >&2; }

[[ -r "${PROMOTE}" ]] || fail "missing ${PROMOTE}"
[[ -r "${GUARD}" ]] || fail "missing ${GUARD}"

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

# promote.sh refuses at its preconditions without a private identifier
# list. A stand-in is enough here: no run below reaches the leak step.
printf '%s\t%s\t%s\n' "Stand-in class" 'zz-standin-[0-9]+' "zz-standin-$((3 + 4))" \
    > "${WORK}/standin-list.tsv"
export EVO_PRIVATE_IDENTIFIER_LIST="${WORK}/standin-list.tsv"

export GIT_AUTHOR_NAME=fixture GIT_AUTHOR_EMAIL=fixture@example.invalid
export GIT_COMMITTER_NAME=fixture GIT_COMMITTER_EMAIL=fixture@example.invalid
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null

# shellcheck source=scripts/release/promote-tag-guard.sh
source "${GUARD}"

ENG="${WORK}/eng"
git init -q -b eng "${ENG}"
mkdir -p "${ENG}/scripts/release"
cp "${PROMOTE}" "${GUARD}" "${ENG}/scripts/release/"
printf 'one\n' >"${ENG}/f"
git -C "${ENG}" add -A
git -C "${ENG}" commit -q -m c1
C1="$(git -C "${ENG}" rev-parse HEAD)"
printf 'two\n' >"${ENG}/f"
git -C "${ENG}" commit -q -am c2
C2="$(git -C "${ENG}" rev-parse HEAD)"
git -C "${ENG}" tag v0.0.1 "${C1}"
git -C "${ENG}" tag v0.0.2 "${C2}"

# Shared: the public checkout is a linked worktree of the eng repo,
# on main, one commit behind eng HEAD.
SHARED="${WORK}/shared"
git -C "${ENG}" worktree add -q -b main "${SHARED}" "${C1}"

# Separate: a distinct clone, on main.
SEP="${WORK}/separate"
git clone -q "${ENG}" "${SEP}"
git -C "${SEP}" checkout -q -b main "${C1}"

want() { # want <label> <expected> <actual>
    [[ "$3" == "$2" ]] || fail "$1: expected '$2', got '$3'"
    pass "$1 -> $2"
}
state() { promote_public_tag_state "$@"; }

# ---- Part 1: the function ------------------------------------------------

want "shared checkout, tag at eng HEAD, public HEAD elsewhere" eng-tag \
    "$(state "${ENG}" "${SHARED}" v0.0.2)"
want "no such tag" absent \
    "$(state "${ENG}" "${SHARED}" v9.9.9)"
want "shared checkout, tag on the public HEAD (not eng HEAD)" published \
    "$(state "${ENG}" "${SHARED}" v0.0.1)"

git -C "${ENG}" tag -f v0.0.2 "${C1}" >/dev/null
want "shared checkout, tag moved off eng HEAD" published \
    "$(state "${ENG}" "${SHARED}" v0.0.2)"
git -C "${ENG}" tag -f v0.0.2 "${C2}" >/dev/null

PUB_AT_ENG="${WORK}/shared-at-eng"
git -C "${ENG}" worktree add -q -b main-at-eng "${PUB_AT_ENG}" "${C2}"
want "shared checkout, public HEAD equals eng HEAD (already promoted)" published \
    "$(state "${ENG}" "${PUB_AT_ENG}" v0.0.2)"

want "separate repository, tag at the eng HEAD commit" published \
    "$(state "${ENG}" "${SEP}" v0.0.2)"
git -C "${SEP}" tag -f v0.0.2 "${C1}" >/dev/null
want "separate repository, tag on another commit" published \
    "$(state "${ENG}" "${SEP}" v0.0.2)"
git -C "${SEP}" tag -f v0.0.2 "${C2}" >/dev/null

want "unreadable public path" published \
    "$(state "${ENG}" "${WORK}/nowhere" v0.0.2)"

# ---- Part 2: promote.sh --dry-run ----------------------------------------

run_promote() { # run_promote <public> [extra args]; sets RC and OUT
    local pub="$1"; shift
    set +e
    OUT="$(bash "${ENG}/scripts/release/promote.sh" --tag v0.0.2 --public-repo "${pub}" \
        --prev-tag v0.0.1 --dry-run "$@" 2>&1)"
    RC=$?
    set -e
}
has() { [[ "${OUT}" == *"$1"* ]]; }

run_promote "${SHARED}"
[[ ${RC} -eq 4 ]] || fail "shared, eng tag at HEAD: expected exit 4 (past the tag guard), got ${RC}: ${OUT}"
has "moves onto the squash commit" || fail "shared, eng tag at HEAD: no move notice: ${OUT}"
has "already exists" && fail "shared, eng tag at HEAD: refused: ${OUT}"
want "promote.sh: eng tag at HEAD in a shared repo proceeds, tag untouched" "${C2}" \
    "$(git -C "${ENG}" rev-parse "refs/tags/v0.0.2^{commit}")"
want "promote.sh: public HEAD untouched by the dry run" "${C1}" "$(git -C "${SHARED}" rev-parse HEAD)"

git -C "${ENG}" tag -f v0.0.2 "${C2}" >/dev/null
git -C "${SEP}" tag -f v0.0.2 "${C1}" >/dev/null
run_promote "${SEP}"
[[ ${RC} -eq 3 ]] || fail "separate repo, other commit: expected exit 3, got ${RC}: ${OUT}"
has "already exists" || fail "separate repo, other commit: no refusal text: ${OUT}"
pass "promote.sh: a separate public repository whose tag is not eng HEAD refuses"

git -C "${SEP}" tag -f v0.0.2 "${C2}" >/dev/null
run_promote "${SEP}"
[[ ${RC} -eq 3 ]] || fail "separate repo, tag at eng HEAD commit: expected exit 3, got ${RC}: ${OUT}"
has "already exists" || fail "separate repo, tag at eng HEAD commit: no refusal text: ${OUT}"
pass "promote.sh: a separate public repository refuses even when its tag equals eng HEAD"

run_promote "${SEP}" --allow-retag
[[ ${RC} -eq 4 ]] || fail "separate repo with --allow-retag: expected exit 4, got ${RC}: ${OUT}"
has "will git tag -f" || fail "separate repo with --allow-retag: no retag warning: ${OUT}"
pass "promote.sh: --allow-retag still lets a published tag move"

# A tag the eng side minted at HEAD, but the eng HEAD has moved on:
# the existing stale-tag guard speaks first and is untouched.
printf 'three\n' >"${ENG}/f"
git -C "${ENG}" commit -q -am c3
run_promote "${SHARED}"
[[ ${RC} -eq 3 ]] || fail "stale eng tag: expected exit 3, got ${RC}: ${OUT}"
has "does not point at HEAD" || fail "stale eng tag: wrong refusal: ${OUT}"
pass "promote.sh: a stale eng tag still refuses before the tag guard"

# ---- Part 3: the tag step -------------------------------------------------

# promote.sh hands the tag step both flags; a dry run stops before it,
# so the call is pinned by its text.
grep -qxF '    promote_apply_tag "${TAG}" "${ALLOW_RETAG}" "${MOVE_ENG_TAG}"' "${PROMOTE}" \
    || fail "promote.sh does not pass ALLOW_RETAG and MOVE_ENG_TAG to promote_apply_tag"
pass "promote.sh passes both flags to the tag step"

# The squash commit lands on the public main, then the tag step runs
# in the public checkout.
git -C "${ENG}" tag -f v0.0.2 "${C2}" >/dev/null
printf 'squash\n' >"${SHARED}/squash"
git -C "${SHARED}" add -A
git -C "${SHARED}" commit -q -m squash
SQUASH="$(git -C "${SHARED}" rev-parse HEAD)"

( cd "${SHARED}" && promote_apply_tag v0.0.2 0 0 ) >/dev/null 2>&1 && fail "tag step: moved an existing tag without permission"
want "tag step: an existing tag stays put without a move" "${C2}" \
    "$(git -C "${SHARED}" rev-parse "refs/tags/v0.0.2^{commit}")"

( cd "${SHARED}" && promote_apply_tag v0.0.2 0 1 ) >/dev/null 2>&1 || fail "tag step: the eng tag did not move"
want "tag step: the eng tag moves onto the squash commit" "${SQUASH}" \
    "$(git -C "${SHARED}" rev-parse "refs/tags/v0.0.2^{commit}")"

git -C "${ENG}" tag -f v0.0.2 "${C2}" >/dev/null
( cd "${SHARED}" && promote_apply_tag v0.0.2 1 0 ) >/dev/null 2>&1 || fail "tag step: --allow-retag did not move the tag"
want "tag step: --allow-retag moves a tag" "${SQUASH}" \
    "$(git -C "${SHARED}" rev-parse "refs/tags/v0.0.2^{commit}")"

( cd "${SHARED}" && promote_apply_tag v0.0.3 0 0 ) >/dev/null 2>&1 || fail "tag step: a new tag was not created"
want "tag step: a new tag is created plainly" "${SQUASH}" \
    "$(git -C "${SHARED}" rev-parse "refs/tags/v0.0.3^{commit}")"

printf 'test-promote-tag-guard: all checks passed\n' >&2
