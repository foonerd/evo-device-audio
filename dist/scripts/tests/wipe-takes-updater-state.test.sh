#!/usr/bin/env bash
# wipe-takes-updater-state.test.sh — the modes that put configuration
# and state back to the shipped defaults also remove the updater's own
# settings and state.
#
# The updater keeps its settings and trust under /etc/evo-updater and
# its state (the chosen channel, the record of what was applied, the
# last check, the history) under /var/lib/evo-updater. Neither is under
# /etc/evo or /var/lib/evo. A wipe that removed only those two left a
# freshly wiped player showing the update history of the install before
# it, on the channel chosen before it.
#
# Read from the shipped files, as install-modes-doc.test.sh does: the
# behaviour from evo-install.sh, the prose from dist/UPDATER.md.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
INSTALLER="$REPO_ROOT/dist/scripts/evo-install.sh"
PLACER="$REPO_ROOT/dist/scripts/install-updater.sh"
DOC="$REPO_ROOT/dist/UPDATER.md"

PASS=0
FAIL=0
ok()  { echo "PASS  $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $1"; FAIL=$((FAIL + 1)); }

for f in "$INSTALLER" "$PLACER" "$DOC"; do
    [[ -r "$f" ]] || { echo "FAIL  not readable: $f" >&2; exit 1; }
done

extract_fn() { sed -n "/^$2() {/,/^}/p" "$1"; }
removes() { extract_fn "$INSTALLER" "$1" | grep -qE "^\s*rm -rf $2\s*$"; }

# --- the two wipes that reset configuration and state take both ---
for fn in wipe_full wipe_config; do
    if removes "$fn" /etc/evo-updater && removes "$fn" /var/lib/evo-updater; then
        ok "$fn removes /etc/evo-updater and /var/lib/evo-updater"
    else
        bad "$fn leaves the updater's settings or state behind"
    fi
done

# --- the mode that keeps configuration keeps the updater's too ---
if extract_fn "$INSTALLER" wipe_user_data | grep -q 'evo-updater'; then
    bad "wipe_user_data touches the updater's files; it keeps configuration"
else
    ok "wipe_user_data leaves the updater's files alone"
fi

# --- nothing else in the installer removes them ---
others="$(awk '
    /^[a-z_]+\(\) \{/ { fn = $1; sub(/\(\)/, "", fn) }
    /^}/ { fn = "" }
    /rm .*evo-updater/ { print (fn == "" ? "<top>" : fn) }
' "$INSTALLER" | sort -u | tr '\n' ' ')"
if [[ "$others" == "wipe_config wipe_full " ]]; then
    ok "only wipe_full and wipe_config remove the updater's files"
else
    bad "the updater's files are removed by: $others"
fi

# --- the placement that follows a wipe puts them back ---
# In each mode's step list the wipe comes before the placement, and
# the placement makes both directories and writes updater.toml when it
# is not there.
order_ok() {
    local mode="$1" wipe="$2" block w p
    block="$(awk -v m="    ${mode})" '$0 == m {on=1} on {print} on && /^        ;;$/ {exit}' "$INSTALLER")"
    w="$(printf '%s\n' "$block" | grep -n "${wipe}" | head -n 1 | cut -d: -f1)"
    p="$(printf '%s\n' "$block" | grep -n 'invoke_bootstrap_placement' | head -n 1 | cut -d: -f1)"
    [[ -n "$w" && -n "$p" && "$w" -lt "$p" ]]
}
if order_ok reinstall 'wipe_full ;' && order_ok wipe-config 'wipe_config ;'; then
    ok "reinstall and wipe-config wipe before the placement"
else
    bad "a wipe does not come before the placement in its mode"
fi
if grep -q '"\$ROOT/etc/evo-updater" "\$ROOT/etc/evo-updater/trust.d"' "$PLACER" \
    && grep -q '"\$ROOT/var/lib/evo-updater"' "$PLACER" \
    && grep -q 'if \[\[ ! -f "\$ROOT/etc/evo-updater/updater.toml" \]\]' "$PLACER"; then
    ok "install-updater.sh makes both directories and writes updater.toml when absent"
else
    bad "install-updater.sh no longer puts the updater's files back from nothing"
fi

# --- the prose says the same ---
ACROSS="$(awk '/^- \*\*Across an install\.\*\*/{on=1} on{print} on&&/keep both directories\.$/{exit}' "$DOC")"
if printf '%s\n' "$ACROSS" | grep -q -- '--mode=reinstall' \
    && printf '%s\n' "$ACROSS" | grep -q -- '--mode=wipe-config' \
    && printf '%s\n' "$ACROSS" | tr '\n' ' ' | grep -q 'remove `/etc/evo-updater` and *`/var/lib/evo-updater`' \
    && printf '%s\n' "$ACROSS" | grep -q -- '--mode=upgrade.*--mode=wipe-user-data.*keep both'; then
    ok "UPDATER.md names the modes that remove the updater's files and the modes that keep them"
else
    bad "UPDATER.md does not say which modes remove the updater's files"
fi

echo "wipe-takes-updater-state.test.sh: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
