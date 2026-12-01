#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# lock-advisories.test.sh — Cargo.lock stays past the published advisories
# the framework's own lock cleared, and past the one that names `lru`.
#
# Each entry is the oldest version of a crate (within the lock's major line)
# that is patched against the advisories named beside it. The workspace lock
# follows the framework's lock for the transitive crates and asks `lru` for
# 0.18.2 or later in the artwork plugin. The test fails when any locked
# version of a listed crate on that line is older, which is how a base commit
# is shown RED (REPO_UNDER_TEST points at another tree).
#
# tokio is listed from 1.53.3 (RUSTSEC-2026-0386). Every release patched
# against it deprecates `AsyncFd::new`, whose replacement is `unsafe` and the
# workspace forbids unsafe code, so nothing here may use `AsyncFd`: the
# Bluetooth link transport reads through a `UnixStream` instead.
#
# Needs python3.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="${REPO_UNDER_TEST:-$(cd "$SCRIPT_DIR/../../.." && pwd)}"

PASS=0
FAIL=0
ok()  { echo "PASS  $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $1"; FAIL=$((FAIL + 1)); }

if [[ ! -f "$REPO_ROOT/Cargo.lock" ]]; then
    bad "no Cargo.lock under $REPO_ROOT"
    echo
    echo "lock-advisories: ${PASS} passed, ${FAIL} failed"
    exit 1
fi

out="$(python3 -I - "$REPO_ROOT/Cargo.lock" <<'PYEOF'
import re, sys
lock = open(sys.argv[1], encoding="utf-8").read()

def ver(s):
    return tuple(int(x) for x in re.findall(r"\d+", s)[:3])

# crate, first patched version on the line, the line's major (minor for 0.x)
FLOOR = [
    ("lru",              "0.18.2",  "",     "RUSTSEC-2026-0253"),
    ("h2",               "0.4.21",  "0.4",  "RUSTSEC-2026-0258"),
    ("quinn-proto",      "0.11.19", "0.11", "RUSTSEC-2026-0185 and six more"),
    ("quinn-udp",        "0.5.16",  "0.5",  "RUSTSEC-2026-0538"),
    ("rustls",           "0.23.46", "0.23", "RUSTSEC-2026-0285, -0346, -0348, -0349"),
    ("rustls-webpki",    "0.103.17", "0.103", "RUSTSEC-2026-0382"),
    ("webpki-roots",     "1.0.12",  "1.",   "RUSTSEC-2026-0381"),
    ("webpki-root-certs", "1.0.12", "1.",   "RUSTSEC-2026-0383"),
    ("url",              "2.5.9",   "2.5",  "RUSTSEC-2026-0592"),
    ("tokio",            "1.53.3",  "1.",   "RUSTSEC-2026-0386"),
    ("rustix",           "1.1.6",   "1.",   "RUSTSEC-2026-0486"),
]
pk = {}
for blk in lock.split("[[package]]")[1:]:
    n = re.search(r'name = "([^"]+)"', blk).group(1)
    v = re.search(r'version = "([^"]+)"', blk).group(1)
    pk.setdefault(n, []).append(v)
for name, floor, line, adv in FLOOR:
    on_line = [v for v in pk.get(name, []) if v.startswith(line)]
    if not on_line:
        print(f"ABSENT {name} {line}")
        continue
    for v in on_line:
        status = "OK" if ver(v) >= ver(floor) else "OLD"
        print(f"{status} {name} {v} {floor} {adv}")
PYEOF
)"

while read -r status name v floor adv; do
    case "$status" in
        OK)     ok "${name} ${v} is ${floor} or later (${adv})" ;;
        OLD)    bad "${name} ${v} is older than ${floor}, which is patched against ${adv}" ;;
        ABSENT) ok "${name} is not in the lock on line ${v}" ;;
    esac
done <<<"$out"

echo
echo "lock-advisories: ${PASS} passed, ${FAIL} failed"
[[ $FAIL -eq 0 ]]
