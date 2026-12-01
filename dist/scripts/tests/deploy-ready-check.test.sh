#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# deploy-ready-check.test.sh — a healthy steward at its default log
# level does not make a deploy warn that it is not ready.
#
# dist/scripts/deploy-distribution.sh used to count info-level lines
# ("evo ready", "fast path listening") in the last 30 seconds of the
# journal and print a WARN when it found none. A steward at its default
# warn level writes none of them, so every healthy deploy warned. The
# check now reads the steward's own client socket (evo.sock) in the
# table of listening unix sockets, and still accepts the info lines
# where the steward writes them; it warns only for a steward that is
# active and shows neither.
#
# This test runs the deploy's own [7/7] ready block (the text between
# the "evo.service active" line and the plugin admission section),
# with `ssh` replaced by a function that runs each command on this
# machine and `sudo`, `journalctl` and `ss` replaced by stand-ins that
# print a fixture, so that:
#
#   1. a warn-level journal with evo.sock listening prints [ok], no WARN;
#   2. an info-level journal with no socket listing prints [ok];
#   3. an active steward with neither still prints the WARN;
#   4. the plugin sockets, a connected (not listening) evo.sock and a
#      plugin that happens to be called evo do not count as ready;
#   5. the journal is read from this start of the steward, not from a
#      fixed 30 second window.
#
# REPO_UNDER_TEST points it at another tree, which is how a base commit
# is shown RED.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="${REPO_UNDER_TEST:-$(cd "$SCRIPT_DIR/../../.." && pwd)}"
DEPLOY="$REPO/dist/scripts/deploy-distribution.sh"

PASS=0
FAIL=0
ok()  { echo "PASS  $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $1"; FAIL=$((FAIL + 1)); }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# ---- the block as deploy has it
block="$(awk '
    /^echo "  \[ok\]  evo\.service active"$/ {on=1; next}
    /^# Verify every OOP plugin this deploy shipped admitted/ {on=0}
    on {print}
' "$DEPLOY")"
if [[ -z "$block" ]]; then
    bad "could not find the ready block in $DEPLOY"
    echo
    echo "deploy-ready-check: ${PASS} passed, ${FAIL} failed"
    exit 1
fi
ok "deploy has a ready block between 'evo.service active' and the admission section"

# ---- stand-ins
FAKE="$WORK/bin"
mkdir -p "$FAKE"
cat >"$FAKE/sudo" <<'EOF'
#!/usr/bin/env bash
[[ "${1:-}" == "-n" ]] && shift
exec "$@"
EOF
cat >"$FAKE/journalctl" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$WORK/journalctl.args"
cat "$WORK/journal.txt"
EOF
cat >"$FAKE/ss" <<EOF
#!/usr/bin/env bash
cat "$WORK/ss.txt"
EOF
chmod +x "$FAKE"/*

ssh() {
    while [[ "${1:-}" == -* ]]; do [[ "$1" == -o ]] && shift; shift; done
    shift
    env PATH="$FAKE:$PATH" bash -c "$1"
}
sleep() { :; }

SS_HEAD='Netid State  Recv-Q Send-Q                 Local Address:Port    Peer Address:Port Process'
ss_table() { # <line>...
    printf '%s\n' "$SS_HEAD" "$@"
}
HEALTHY_SS="$(ss_table \
    'u_str LISTEN 0      0                  /var/run/evo/evo.sock 273747            * 0' \
    'u_str LISTEN 0      0                     /run/evo/fast.sock 273748            * 0' \
    'u_str LISTEN 0      0   /run/evo/plugins/org.evoframework.network.sock 273900            * 0')"

# Read by the deploy block under eval.
# shellcheck disable=SC2034
STEWARD_STARTED_AT="2026-12-01 04:47:30"
# shellcheck disable=SC2034
SSH_TARGET="lab@target"
# shellcheck disable=SC2034
REPO_ROOT="$REPO"

run_block() { # <journal> <ss table>
    printf '%s\n' "$1" >"$WORK/journal.txt"
    printf '%s\n' "$2" >"$WORK/ss.txt"
    : >"$WORK/journalctl.args"
    BLOCK_RC=0
    BLOCK_OUT="$(eval "$block" 2>&1)" || BLOCK_RC=$?
}

# A warn-level steward writes only warnings, and only when something is wrong.
WARN_LEVEL_JOURNAL='Dec 01 04:47:31 host evo[4242]: some unrelated notice at warn level'

# ---- 1. healthy, warn level: no false WARN
run_block "$WARN_LEVEL_JOURNAL" "$HEALTHY_SS"
if grep -q '\[ok\]' <<<"$BLOCK_OUT" && ! grep -q 'WARN' <<<"$BLOCK_OUT"; then
    ok "a warn-level steward with evo.sock listening prints [ok] and no WARN"
else
    bad "a healthy warn-level steward is reported as not ready: ${BLOCK_OUT}"
fi
if grep -q 'evo.sock' <<<"$BLOCK_OUT"; then
    ok "the [ok] line names the socket that carried it"
else
    bad "the [ok] line does not name the socket: ${BLOCK_OUT}"
fi
if (( BLOCK_RC == 0 )); then ok "the block does not stop the deploy"; else bad "the block exits ${BLOCK_RC}"; fi

# ---- 5. read from this start
if grep -q "2026-12-01 04:47:30" "$WORK/journalctl.args"; then
    ok "the journal is read from this start of the steward"
else
    bad "the journal is not read from the steward's start: $(cat "$WORK/journalctl.args")"
fi
if grep -q -- '30 seconds ago' "$WORK/journalctl.args"; then
    bad "the journal is read from a fixed 30 second window"
else
    ok "no fixed 30 second window"
fi

# ---- 2. info level, no socket table
run_block 'evo ready
fast path listening' "$SS_HEAD"
if grep -q '\[ok\]' <<<"$BLOCK_OUT" && ! grep -q 'WARN' <<<"$BLOCK_OUT"; then
    ok "an info-level journal with ready lines still prints [ok]"
else
    bad "ready lines in the journal are not accepted: ${BLOCK_OUT}"
fi

# ---- 3. neither: the check is not deleted
run_block "$WARN_LEVEL_JOURNAL" "$SS_HEAD"
if grep -q 'WARN' <<<"$BLOCK_OUT" && ! grep -q '\[ok\]' <<<"$BLOCK_OUT"; then
    ok "an active steward with no listening socket and no ready line warns"
else
    bad "the warning is gone for a steward that shows nothing: ${BLOCK_OUT}"
fi
if (( BLOCK_RC == 0 )); then ok "the warning does not stop the deploy"; else bad "the warning exits ${BLOCK_RC}"; fi

# ---- 4. what does not count
run_block "$WARN_LEVEL_JOURNAL" "$(ss_table \
    'u_str LISTEN 0      0                     /run/evo/fast.sock 273748            * 0' \
    'u_str LISTEN 0      0   /run/evo/plugins/org.evoframework.network.sock 273900            * 0' \
    'u_str LISTEN 0      0   /run/evo/plugins/evo.sock 273901            * 0')"
if grep -q 'WARN' <<<"$BLOCK_OUT"; then
    ok "plugin sockets (even one called evo) and fast.sock do not count as the steward listening"
else
    bad "a plugin socket is taken for the steward's: ${BLOCK_OUT}"
fi
run_block "$WARN_LEVEL_JOURNAL" "$(ss_table \
    'u_str ESTAB  0      0                  /var/run/evo/evo.sock 273747            * 0')"
if grep -q 'WARN' <<<"$BLOCK_OUT"; then
    ok "a connected evo.sock that is not listening does not count"
else
    bad "a non-listening evo.sock counts as ready: ${BLOCK_OUT}"
fi

echo
echo "deploy-ready-check: ${PASS} passed, ${FAIL} failed"
[[ $FAIL -eq 0 ]]
