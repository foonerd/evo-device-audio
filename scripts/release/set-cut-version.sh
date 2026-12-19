#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# set-cut-version.sh — cut(V): write the named cut through this repo.
#
# There is one operation, cut(V). V is the only input
# (MAJOR.MINOR.PATCH.CUT). Slot keys and piece-pins for the
# pieces this cut mints take that V. Cargo stays three components.
#
# Writes:
#   CUT_VERSION                         V
#   scripts/release/piece-pins.toml     steward/ui/kiosk/dist/boot → V
#   dist/scripts/evo-install.sh         the one default bundle URL → release vV
#   INSTALL.md                          the same URL in the operator text,
#                                       and the ref of every raw installer
#                                       script URL in it
#
# The installer's default bundle is the release of the cut it ships in.
# It is written here, never by hand: each file must hold exactly one
# such URL, and a file with none or with several fails the writer.
#
# The install text curls the installer script itself. That curl names
# the cut, vV, never main: the command a player runs is the one the cut
# proved. Every raw installer script URL in INSTALL.md takes the ref vV
# (it holds main, or the tag of the cut before). A doc with none fails
# the writer before anything is written.
#
# Usage: scripts/release/set-cut-version.sh V
set -euo pipefail

V="${1:-}"
if ! [[ "${V}" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "cut(V): V must be MAJOR.MINOR.PATCH.CUT, got '${V}'" >&2
    exit 2
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "${ROOT}"

BUNDLE_BASE="https://github.com/foonerd/evo-device-audio-artefacts/releases/download"
INSTALLER=dist/scripts/evo-install.sh
INSTALL_DOC=INSTALL.md
for f in "${INSTALLER}" "${INSTALL_DOC}"; do
    [[ -f "${f}" ]] || { echo "cut(V): missing ${f}" >&2; exit 2; }
done

# Read and check both files before anything is written. Each holds
# exactly one default bundle URL; the tag after it is the only part
# that moves.
python3 - "${V}" "${BUNDLE_BASE}" "${INSTALL_DOC}" "${INSTALLER}" "${INSTALL_DOC}" <<'PY'
import re, sys
v, base, doc = sys.argv[1], sys.argv[2], sys.argv[3]
pat = re.compile(re.escape(base) + r"/v[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+")
new = f"{base}/v{v}"
# The raw installer script URL of this repository (not the artefacts
# repository): the ref is main, or the tag of an earlier cut.
raw = re.compile(
    r"(https://raw\.githubusercontent\.com/foonerd/evo-device-audio/)"
    r"(?:main|v[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+)"
    r"(/dist/scripts/evo-install\.sh)"
)
outs = {}
for path in sys.argv[4:]:
    src = open(path).read()
    n = len(pat.findall(src))
    if n != 1:
        sys.exit(f"cut(V): {path} holds {n} default bundle URLs, expected exactly 1")
    out = pat.sub(new, src)
    if path == doc:
        m = len(raw.findall(out))
        if m < 1:
            sys.exit(f"cut(V): {path} holds no raw installer script URL, expected at least 1")
        out = raw.sub(rf"\g<1>v{v}\g<2>", out)
    outs[path] = out
for path, text in outs.items():
    open(path, "w").write(text)
PY

printf '%s\n' "${V}" > CUT_VERSION

PINS=scripts/release/piece-pins.toml
[[ -f "${PINS}" ]] || { echo "cut(V): missing ${PINS}" >&2; exit 2; }

python3 - "${PINS}" "${V}" <<'PY'
import re, sys
path, v = sys.argv[1], sys.argv[2]
src = open(path).read()
# Pins that move with every cut(V). Every piece the installer writes
# is minted for the cut it ships in, so no pin stays on an older slot.
for key in (
    "evo-device-audio",
    "evo-ui-shell",
    "evo-ui-runtime",
    "evo-kiosk",
    "evo-device-boot",
    "evo-device-audio-dist",
):
    pat = rf'(?m)^({re.escape(key)}\s*=\s*")[^"]*(")'
    out, n = re.subn(pat, rf'\g<1>{v}\2', src, count=1)
    if n != 1:
        sys.exit(f"cut(V): no pin line for {key} in {path}")
    src = out
open(path, "w").write(src)
PY

echo "cut(${V}): CUT_VERSION=${V}; piece-pins steward/ui/kiosk/boot/dist → ${V}; default bundle URL and the install curl → v${V}"
