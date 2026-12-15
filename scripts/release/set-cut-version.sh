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
#   INSTALL.md                          the same URL in the operator text
#
# The installer's default bundle is the release of the cut it ships in.
# It is written here, never by hand: each file must hold exactly one
# such URL, and a file with none or with several fails the writer.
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
python3 - "${V}" "${BUNDLE_BASE}" "${INSTALLER}" "${INSTALL_DOC}" <<'PY'
import re, sys
v, base = sys.argv[1], sys.argv[2]
pat = re.compile(re.escape(base) + r"/v[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+")
new = f"{base}/v{v}"
outs = {}
for path in sys.argv[3:]:
    src = open(path).read()
    n = len(pat.findall(src))
    if n != 1:
        sys.exit(f"cut(V): {path} holds {n} default bundle URLs, expected exactly 1")
    outs[path] = pat.sub(new, src)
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

echo "cut(${V}): CUT_VERSION=${V}; piece-pins steward/ui/kiosk/boot/dist → ${V}; default bundle URL → v${V}"
