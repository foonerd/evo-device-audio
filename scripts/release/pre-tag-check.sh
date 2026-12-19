#!/usr/bin/env bash
#
# pre-tag-check.sh — run the full pre-tag verification chain
# before the operator mints a release tag on foonerd/evo-device-audio.
#
# Mirrors the evo-core-eng discipline: five workspace gates plus
# two distribution-specific gates (catalogue-schemas alignment
# preflight + the release-cut build-time lint).
#
# Run this immediately before `git tag <release>`. Exits 0 only
# when every gate is clean.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "${REPO_ROOT}"

log_step() { printf '\n[pre-tag] %s\n' "$*" >&2; }
log_ok()   { printf '[pre-tag] OK: %s\n' "$*" >&2; }
log_fail() { printf '[pre-tag] FAIL: %s\n' "$*" >&2; }

# -------------------------------------------------------------
# Gates 1-3 + rustdoc: compulsory cargo workout
# Cut trees are pin-flipped; --locked matches the published lock.
# Sitting [patch] trees use the script without --locked.
# -------------------------------------------------------------

log_step "Gates 1-3 + rustdoc: scripts/preflight/check-cargo-workout.sh --locked"
if ! bash "${REPO_ROOT}/scripts/preflight/check-cargo-workout.sh" --locked; then
    log_fail "cargo workout (clean / fmt / clippy / test / rustdoc) failed"
    exit 1
fi
log_ok "cargo workout clean"

# -------------------------------------------------------------
# Gate 4a: SPDX headers on crates/ + plugins/
# -------------------------------------------------------------

log_step "Gate 4a/7: scripts/preflight/check-spdx-headers.sh"
if [[ -x "${REPO_ROOT}/scripts/preflight/check-spdx-headers.sh" ]]; then
    if ! bash "${REPO_ROOT}/scripts/preflight/check-spdx-headers.sh"; then
        log_fail "SPDX header gate hit"
        exit 1
    fi
else
    log_fail "scripts/preflight/check-spdx-headers.sh missing"
    exit 1
fi

# -------------------------------------------------------------
# Gate 4: public-leak grep
# -------------------------------------------------------------

log_step "Gate 4/7: scripts/preflight/check-public-leaks.sh"
if [[ -x "${REPO_ROOT}/scripts/preflight/check-public-leaks.sh" ]]; then
    if ! bash "${REPO_ROOT}/scripts/preflight/check-public-leaks.sh"; then
        log_fail "leak gate hit"
        exit 1
    fi
else
    log_fail "scripts/preflight/check-public-leaks.sh missing"
    exit 1
fi

log_step "Gate 4b/7: scripts/preflight/check-public-leaks-positive.sh"
if [[ -x "${REPO_ROOT}/scripts/preflight/check-public-leaks-positive.sh" ]]; then
    if ! bash "${REPO_ROOT}/scripts/preflight/check-public-leaks-positive.sh"; then
        log_fail "leak positive-control did not fire"
        exit 1
    fi
else
    log_fail "scripts/preflight/check-public-leaks-positive.sh missing"
    exit 1
fi

log_step "Gate 4d/7: scripts/release/test-promote-leak-step.sh"
if [[ -x "${REPO_ROOT}/scripts/release/test-promote-leak-step.sh" ]]; then
    if ! bash "${REPO_ROOT}/scripts/release/test-promote-leak-step.sh"; then
        log_fail "the promote's leak step does not read its staging tree"
        exit 1
    fi
else
    log_fail "scripts/release/test-promote-leak-step.sh missing"
    exit 1
fi

log_step "Gate 4e/7: scripts/release/test-check-release-commits.sh"
if ! bash "${REPO_ROOT}/scripts/release/test-check-release-commits.sh"; then
    log_fail "promote does not fix the release identity, or does not read its outgoing commits and tag"
    exit 1
fi

log_step "Gate 4f/7: scripts/release/test-publish-bundle-commit-identity.sh"
if ! bash "${REPO_ROOT}/scripts/release/test-publish-bundle-commit-identity.sh"; then
    log_fail "the distribution pointer commit does not carry a stated identity"
    exit 1
fi

log_step "Gate 4c/7: scripts/preflight/check-commit-message.sh --head"
if [[ -x "${REPO_ROOT}/scripts/preflight/check-commit-message.sh" \
    && -x "${REPO_ROOT}/scripts/preflight/check-commit-message-positive.sh" ]]; then
    if ! bash "${REPO_ROOT}/scripts/preflight/check-commit-message-positive.sh"; then
        log_fail "commit-message positive-control did not fire"
        exit 1
    fi
    if ! bash "${REPO_ROOT}/scripts/preflight/check-commit-message.sh" --head; then
        log_fail "HEAD commit message leak"
        exit 1
    fi
else
    log_fail "scripts/preflight/check-commit-message.sh or its positive control missing"
    exit 1
fi

# -------------------------------------------------------------
# Gate 5: catalogue-schemas alignment (foot-lock preflight)
# -------------------------------------------------------------

log_step "Gate 5/7: scripts/preflight/check-catalogue-schemas-alignment.sh"
if [[ -x "${REPO_ROOT}/scripts/preflight/check-catalogue-schemas-alignment.sh" ]]; then
    if ! bash "${REPO_ROOT}/scripts/preflight/check-catalogue-schemas-alignment.sh"; then
        log_fail "catalogue-schemas alignment gate hit"
        log_fail "Fix: reconcile plugins/*/manifest.toml shelf/shape against foonerd/evo-catalogue-schemas"
        exit 1
    fi
else
    log_fail "scripts/preflight/check-catalogue-schemas-alignment.sh missing"
    exit 1
fi

# -------------------------------------------------------------
# Gate 6: the release-cut build-time lint
# -------------------------------------------------------------

log_step "Gate 6/7: dist/release/build-time-lint.sh"
if [[ -x "${REPO_ROOT}/dist/release/build-time-lint.sh" ]]; then
    if ! env REPO_ROOT="${REPO_ROOT}" bash "${REPO_ROOT}/dist/release/build-time-lint.sh"; then
        log_fail "build-time-lint gate hit"
        exit 1
    fi
else
    log_fail "dist/release/build-time-lint.sh missing"
    exit 1
fi

# -------------------------------------------------------------
# Gate 7: workspace build
# -------------------------------------------------------------

log_step "Gate 7/7: cargo build --workspace --locked"
if ! cargo build --workspace --locked; then
    log_fail "workspace build failed"
    exit 1
fi
log_ok "workspace build clean"

# -------------------------------------------------------------
# All gates clean
# -------------------------------------------------------------

cat >&2 <<'BANNER'

[pre-tag] All seven gates clean. Ready for tag mint.

Next steps:
  1. Run dist/release/harness/run-all.sh to produce signed
     evidence across every supported (primitive x arch) pair.
  2. Verify with dist/release/preflight-cut.sh.
  3. Mint the tag: v<MAJOR>.<MINOR>.<PATCH>[.<CLOSURE>][-<PRERELEASE>]
     Tag-format regex enforced at publish:
       ^v[0-9]+\.[0-9]+\.[0-9]+(\.[0-9]+)?(-[0-9A-Za-z.-]+)?$
  4. Run scripts/release/promote.sh to drive the
     eng -> public squash-and-scrub.
BANNER
