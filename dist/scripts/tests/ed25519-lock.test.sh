#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# ed25519-lock.test.sh — the workspace signs and verifies with
# ed25519-dalek 3 on a patched curve25519-dalek.
#
# On the AVX-512 backend of curve25519-dalek 4.x, scalar multiplication with
# an attacker-chosen point can return a wrong result (RUSTSEC-2026-0620).
# The fix is curve25519-dalek 5.1.0, which only ed25519-dalek 3 builds on, so
# the workspace asks for ed25519-dalek 3 and the framework crates it links
# must do the same, or two Ed25519 stacks sit in one lock and 4.x stays in
# it. This test fails when:
#
#   1. any curve25519-dalek in Cargo.lock is older than 5.1.0;
#   2. any ed25519-dalek in Cargo.lock is older than 3;
#   3. the workspace manifest asks for ed25519-dalek older than 3;
#   4. the workspace patches the framework crates to the sibling checkout
#      yet Cargo.lock still takes a framework crate from the published
#      repository (a crate would be linked twice).
#
# REPO_UNDER_TEST points it at another tree, which is how a base commit is
# shown RED. Needs python3.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="${REPO_UNDER_TEST:-$(cd "$SCRIPT_DIR/../../.." && pwd)}"

PASS=0
FAIL=0
ok()  { echo "PASS  $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $1"; FAIL=$((FAIL + 1)); }

if [[ ! -f "$REPO_ROOT/Cargo.lock" || ! -f "$REPO_ROOT/Cargo.toml" ]]; then
    bad "no Cargo.lock / Cargo.toml under $REPO_ROOT"
    echo
    echo "ed25519-lock: ${PASS} passed, ${FAIL} failed"
    exit 1
fi

out="$(python3 -I - "$REPO_ROOT" <<'PYEOF'
import re, sys
root = sys.argv[1]
lock = open(f"{root}/Cargo.lock", encoding="utf-8").read()
toml = open(f"{root}/Cargo.toml", encoding="utf-8").read()

def ver(s):
    return tuple(int(x) for x in re.findall(r"\d+", s)[:3])

pkgs = []
for blk in lock.split("[[package]]")[1:]:
    name = re.search(r'name = "([^"]+)"', blk).group(1)
    version = re.search(r'version = "([^"]+)"', blk).group(1)
    src = re.search(r'source = "([^"]+)"', blk)
    pkgs.append((name, version, src.group(1) if src else ""))

curve = [v for n, v, _ in pkgs if n == "curve25519-dalek"]
ed = [v for n, v, _ in pkgs if n == "ed25519-dalek"]
print("CURVE " + " ".join(curve))
print("ED " + " ".join(ed))
print("CURVE_OLD " + " ".join(v for v in curve if ver(v) < (5, 1, 0)))
print("ED_OLD " + " ".join(v for v in ed if ver(v) < (3, 0, 0)))
m = re.search(r'^ed25519-dalek\s*=\s*"([^"]+)"', toml, re.M)
print("MANIFEST " + (m.group(1) if m else "none"))
patched = bool(re.search(r'^\[patch\."https://github\.com/foonerd/evo-core\.git"\]', toml, re.M))
print("PATCHED " + ("yes" if patched else "no"))
twice = sorted(n for n, _, s in pkgs if "github.com/foonerd/evo-core.git" in s)
print("TWICE " + " ".join(twice))
PYEOF
)"

field() { sed -n "s/^$1 //p" <<<"$out"; }

if [[ -z "$(field CURVE_OLD)" && -n "$(field CURVE)" ]]; then
    ok "every curve25519-dalek in the lock is 5.1.0 or later ($(field CURVE))"
else
    bad "the lock carries curve25519-dalek older than 5.1.0: $(field CURVE_OLD) (lock has: $(field CURVE))"
fi
if [[ -z "$(field ED_OLD)" && -n "$(field ED)" ]]; then
    ok "every ed25519-dalek in the lock is 3 or later ($(field ED))"
else
    bad "the lock carries ed25519-dalek older than 3: $(field ED_OLD) (lock has: $(field ED))"
fi
manifest="$(field MANIFEST)"
if [[ "$manifest" =~ ^[=^~]?3 ]]; then
    ok "the workspace manifest asks for ed25519-dalek ${manifest}"
else
    bad "the workspace manifest asks for ed25519-dalek '${manifest}', not 3"
fi
if [[ "$(field PATCHED)" == "yes" && -n "$(field TWICE)" ]]; then
    bad "the framework crates are patched to the sibling checkout, yet the lock still takes these from the published repository: $(field TWICE)"
else
    ok "no framework crate is linked from two sources"
fi

echo
echo "ed25519-lock: ${PASS} passed, ${FAIL} failed"
[[ $FAIL -eq 0 ]]
