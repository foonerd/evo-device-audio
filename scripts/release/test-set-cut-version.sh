#!/usr/bin/env bash
# test-set-cut-version.sh — the cut(V) contract for piece-pins.toml.
# Every pin the installer composes (steward, glass shell and runtime,
# kiosk, boot theme, dist) takes V. A pin left on an older slot ships
# an older tree under the new tag, so no pin may stay behind, and a
# piece added to the file later must move too. The installer's default
# bundle URL (and the same URL in INSTALL.md) is written by the same
# operation: exactly one per file, and a file with none or several
# fails the writer.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SCRIPT="${ROOT}/scripts/release/set-cut-version.sh"
PINS="${ROOT}/scripts/release/piece-pins.toml"
INSTALLER="${ROOT}/dist/scripts/evo-install.sh"
DOC="${ROOT}/INSTALL.md"

fail() { printf 'test-set-cut-version FAIL: %s\n' "$*" >&2; exit 1; }
pass() { printf 'test-set-cut-version OK: %s\n' "$*" >&2; }

[[ -r "${SCRIPT}" ]] || fail "missing ${SCRIPT}"
[[ -r "${PINS}" ]] || fail "missing ${PINS}"
[[ -r "${INSTALLER}" ]] || fail "missing ${INSTALLER}"
[[ -r "${DOC}" ]] || fail "missing ${DOC}"

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
BASE="https://github.com/foonerd/evo-device-audio-artefacts/releases/download"

# A fresh fixture tree: $1 = directory.
make_fixture() {
    mkdir -p "$1/scripts/release" "$1/dist/scripts"
    cp "${SCRIPT}" "$1/scripts/release/set-cut-version.sh"
    cp "${PINS}" "$1/scripts/release/piece-pins.toml"
    cp "${INSTALLER}" "$1/dist/scripts/evo-install.sh"
    cp "${DOC}" "$1/INSTALL.md"
}
make_fixture "${WORK}"

V="9.8.7.6"
bash "${WORK}/scripts/release/set-cut-version.sh" "${V}" >/dev/null

[[ "$(tr -d '[:space:]' < "${WORK}/CUT_VERSION")" == "${V}" ]] \
    || fail "CUT_VERSION is not ${V}"
pass "CUT_VERSION=${V}"

# Every key under [pins] must now be V. A piece added to the file later
# and not named by the writer stays on its old slot, and this fails.
python3 - "${WORK}/scripts/release/piece-pins.toml" "${V}" <<'PY' \
    || fail "a pin did not move to ${V}"
import sys, tomllib
with open(sys.argv[1], "rb") as f:
    pins = tomllib.load(f)["pins"]
want = sys.argv[2]
stale = {k: v for k, v in pins.items() if v != want}
if stale:
    sys.exit("pins left behind: " + ", ".join(f"{k}={v}" for k, v in sorted(stale.items())))
PY
pass "every pin takes ${V}"

# The six pieces the installer writes are all named pins.
for piece in evo-device-audio evo-ui-shell evo-ui-runtime evo-kiosk \
    evo-device-boot evo-device-audio-dist; do
    grep -qE "^${piece}[[:space:]]*=[[:space:]]*\"${V}\"" \
        "${WORK}/scripts/release/piece-pins.toml" \
        || fail "no ${piece} pin at ${V}"
done
pass "steward, shell, runtime, kiosk, boot and dist pins at ${V}"

# The default bundle URL: one line in the installer and one in the
# operator text, both at v${V} and nothing else in either file moved.
for f in dist/scripts/evo-install.sh INSTALL.md; do
    [[ "$(grep -c "${BASE}/v[0-9.]*" "${WORK}/${f}")" -ge 1 ]] || fail "${f}: no default bundle URL after the write"
    [[ "$(grep -o "${BASE}/v[0-9][0-9.]*" "${WORK}/${f}" | sort -u)" == "${BASE}/v${V}" ]] \
        || fail "${f}: the default bundle URL is not v${V}"
done
grep -q "^EVO_BUNDLE_URL_BASE=\"\${EVO_BUNDLE_URL_BASE:-${BASE}/v${V}}\"\$" "${WORK}/dist/scripts/evo-install.sh" \
    || fail "the installer default line is not the one expected at v${V}"
pass "the installer default and INSTALL.md name ${BASE}/v${V}"

# Nothing but the tag moved: put the old tag back and the files are the shipped ones.
OLD="$(grep -o "${BASE}/v[0-9][0-9.]*" "${INSTALLER}" | sort -u)"
[[ "$(wc -l <<<"${OLD}")" -eq 1 ]] || fail "the shipped installer holds more than one default bundle URL"
for f in dist/scripts/evo-install.sh INSTALL.md; do
    src="${ROOT}/${f}"
    [[ "$(sed "s|${BASE}/v${V}|${OLD}|g" "${WORK}/${f}" | cmp - "${src}" >/dev/null 2>&1 && echo same)" == "same" ]] \
        || fail "${f}: the writer changed more than the tag"
done
pass "only the tag moved in the installer and INSTALL.md"

# A missing line fails the writer; so do two lines.
for file in dist/scripts/evo-install.sh INSTALL.md; do
    W2="$(mktemp -d)"; make_fixture "${W2}"
    sed -i "s|${BASE}/v[0-9][0-9.]*|NOT-A-BUNDLE-URL|" "${W2}/${file}"
    if bash "${W2}/scripts/release/set-cut-version.sh" "${V}" >/dev/null 2>&1; then
        fail "the writer passed with no default bundle URL in ${file}"
    fi
    [[ ! -e "${W2}/CUT_VERSION" ]] || fail "the writer wrote CUT_VERSION although ${file} had no URL"
    rm -rf "${W2}"

    W3="$(mktemp -d)"; make_fixture "${W3}"
    printf '\n# again: %s/v0.0.0.1\n' "${BASE}" >> "${W3}/${file}"
    if bash "${W3}/scripts/release/set-cut-version.sh" "${V}" >/dev/null 2>&1; then
        fail "the writer passed with two default bundle URLs in ${file}"
    fi
    rm -rf "${W3}"
done
pass "a missing or a doubled default bundle URL fails the writer, before CUT_VERSION is written"
