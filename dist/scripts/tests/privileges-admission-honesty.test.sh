#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# privileges-admission-honesty.test.sh — a plugin's privileges record does
# not promise the steward a mode the steward does not have.
#
# The parity gate refuses to admit a plugin whose declared required binary
# is absent from the host, whatever that binary's `failure_mode` says; it
# checks presence only. Several records said otherwise: "warn at admission
# and mark the plugin degraded with reason `x_missing`", "admission degrades
# to Unhealthy", "admission does not refuse". The reason codes existed
# nowhere else, and the plugins set no degraded state for a missing program.
# This test fails when a record again:
#
#   1. promises a warning, a degraded state, an Unhealthy state or a
#      reason code at install or admission for a missing declared binary
#      (in a failure_mode, a comment, anywhere in the file);
#   2. says admission "does not refuse" or may "degrade" instead of refusing;
#   3. gives a required_binaries entry on network, network.shares,
#      network.smb-server or storage.usb a failure_mode that does not begin
#      with the refusal, which is what the gate does;
#   4. declares or grants a program no code runs: `rfkill` (the network plugin
#      reads /sys/class/rfkill and runs no rfkill command) as a capability
#      intent, a required binary or a sudoers grant, or `blockdev` (volume
#      size comes from lsblk) as a required binary of storage.usb.
#
# The error class each capability intent names (Permanent or Transient) is
# pinned where the code lives: each of the four plugins has a unit test that
# calls its own error mapping and compares it with the record.
#
# REPO_UNDER_TEST points it at another tree, which is how a base commit is
# shown RED. Needs python3 with PyYAML.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="${REPO_UNDER_TEST:-$(cd "$SCRIPT_DIR/../../.." && pwd)}"

PASS=0
FAIL=0
ok()  { echo "PASS  $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $1"; FAIL=$((FAIL + 1)); }

out="$(python3 -I - "$REPO_ROOT" <<'PYEOF'
import glob, os, re, sys
import yaml

root = sys.argv[1]
files = sorted(glob.glob(os.path.join(root, "plugins", "*", "privileges.yaml")))
if not files:
    print("NONE")
    sys.exit(0)

# What the record may not promise at install or admission.
FORBIDDEN = [
    (r"warn(s|ing)?\s+at\s+(install|admission)", "promises a warning at install or admission"),
    (r"degrad\w*\s+(at|on)\s+admission", "promises a degraded state at admission"),
    (r"admission\s+(degrad\w*|does\s+not\s+refuse|warns?)", "says admission degrades, warns or does not refuse"),
    (r"mark(s|ed)?\s+the\s+plugin\s+degraded", "promises a degraded plugin"),
    (r"degrade\s+to\s+.?unhealthy", "promises an Unhealthy state"),
    (r"with\s+reason\s+`[a-z0-9_]+_missing`", "names an invented reason code"),
    (r"must\s+refuse\s+or\s+degrade", "says admission may degrade instead of refusing"),
]
GATE_PLUGINS = {
    "org.evoframework.network",
    "org.evoframework.network.shares",
    "org.evoframework.network.smb-server",
    "org.evoframework.storage.usb",
}

problems = []
for f in files:
    plugin = os.path.basename(os.path.dirname(f))
    text = open(f, encoding="utf-8").read()
    for pat, why in FORBIDDEN:
        for m in re.finditer(pat, text, re.I):
            line = text.count("\n", 0, m.start()) + 1
            problems.append(f"{plugin}: line {line} {why}: ...{m.group(0)}...")
    if plugin in GATE_PLUGINS:
        rec = yaml.safe_load(text)
        for e in rec.get("required_binaries") or []:
            fm = str(e.get("failure_mode", "")).strip()
            if not fm.lower().startswith("refuse to admit"):
                problems.append(
                    f"{plugin}: required binary {e.get('name')} failure_mode does not begin "
                    f"with the refusal the gate gives: {fm[:60]!r}")
# 4. Programs nothing runs stay out of the records and the sudoers grant.
UNUSED = {
    "org.evoframework.network": ("rfkill",),
    "org.evoframework.storage.usb": ("blockdev",),
}
for plugin, names in UNUSED.items():
    f = os.path.join(root, "plugins", plugin, "privileges.yaml")
    rec = yaml.safe_load(open(f, encoding="utf-8"))
    declared = {str(e.get("name")) for e in rec.get("required_binaries") or []}
    intents = {str(c.get("id")) for c in rec.get("capability_intent") or []}
    for n in names:
        if n in declared:
            problems.append(f"{plugin}: required binary {n} is declared but no code runs it")
        if f"{n}_invocation" in intents:
            problems.append(f"{plugin}: capability intent {n}_invocation is declared but no code runs {n}")
sud = os.path.join(root, "dist", "sudoers.d", "evo-network-nm.in")
if os.path.exists(sud):
    for i, line in enumerate(open(sud, encoding="utf-8").read().splitlines(), 1):
        if re.search(r"/rfkill\b|EVO_RFKILL", line) and not line.lstrip().startswith("#"):
            problems.append(f"evo-network-nm.in line {i} grants rfkill, which nothing runs")
print(f"CHECKED {len(files)}")
for p in problems:
    print("PROBLEM " + p)
PYEOF
)"

if grep -q '^NONE' <<<"$out"; then
    bad "no plugins/*/privileges.yaml under $REPO_ROOT"
    echo
    echo "privileges-admission-honesty: ${PASS} passed, ${FAIL} failed"
    exit 1
fi
checked="$(sed -n 's/^CHECKED //p' <<<"$out")"
ok "read ${checked} privileges records"

problems="$(grep '^PROBLEM ' <<<"$out" | sed 's/^PROBLEM //' || true)"
if [[ -z "$problems" ]]; then
    ok "no record promises a warning, a degraded state or a reason code at admission"
    ok "every required binary of network, network.shares, network.smb-server and storage.usb begins with the refusal"
    ok "no record or sudoers grant declares rfkill or blockdev, which no code runs"
else
    while IFS= read -r line; do
        bad "$line"
    done <<<"$problems"
fi

echo
echo "privileges-admission-honesty: ${PASS} passed, ${FAIL} failed"
[[ $FAIL -eq 0 ]]
