#!/usr/bin/env bash
# upgrade-in-place.test.sh — `--mode=upgrade` upgrades an installed
# player in place and keeps its state.
#
# What the mode must do, and what it must never do:
#   - refuse a host that has no Evo, before it changes anything;
#   - refuse --keep-music (the flag belongs to the reinstall alone);
#   - verify the bundle first, then update and upgrade the operating
#     system keeping the operator's configuration files, then replace
#     /opt/evo and place the install flow, then prove the library hash;
#   - never call the full wipe, never put packaged configuration files
#     back, never set the library aside, never remove the state.
#
# The installer is read from the shipped file. The functions under
# test are extracted from it, and the dispatch of the upgrade mode is
# run with every host-touching call stubbed to a recorder, so a call
# the mode must not make shows up as a FORBIDDEN line.

# The functions eval'd out of the installer read variables set here.
# shellcheck disable=SC2034
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALLER="$(cd "$SCRIPT_DIR/.." && pwd)/evo-install.sh"
DOC="$(cd "$SCRIPT_DIR/../../.." && pwd)/INSTALL.md"

PASS=0
FAIL=0
ok()  { echo "PASS  $*"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }

SCRATCH="$(mktemp -d)"
trap 'rm -rf "$SCRATCH"' EXIT

[[ -r "$INSTALLER" ]] || { echo "FAIL  evo-install.sh not readable" >&2; exit 1; }

fn_body() {  # name -> the function text, from the shipped file
    awk -v n="$1" '$0 ~ "^"n"\\(\\) \\{" {on=1} on{print} on&&/^\}$/{exit}' "$INSTALLER"
}

# --- the mode is accepted, and --keep-music is refused with it -------------
out="$(bash "$INSTALLER" --mode=bogus 2>&1)" && rc=0 || rc=$?
if [[ "$rc" -eq 1 ]] && grep -q 'install|reinstall|upgrade|wipe-config|wipe-user-data' <<<"$out"; then
    ok "the mode list names upgrade"
else
    bad "the mode list does not name upgrade (rc=$rc)"
fi

out="$(bash "$INSTALLER" --mode=upgrade --keep-music 2>&1)" && rc=0 || rc=$?
if [[ "$rc" -eq 1 ]] && grep -q -- '--keep-music is valid only with --mode=reinstall' <<<"$out"; then
    ok "upgrade --keep-music is refused with exit 1"
else
    bad "upgrade --keep-music not refused (rc=$rc)"
fi

if grep -q 'PRIMITIVE_ID="p5_in_place_upgrade"' "$INSTALLER"; then
    ok "the mode has its own primitive id"
else
    bad "primitive id p5_in_place_upgrade missing"
fi

# --- a host with no Evo is refused before anything is changed ---------------
eval "$(fn_body upgrade_installed_check)"

full="$SCRATCH/full"
mk_installed() {  # $1 = root
    mkdir -p "$1/opt/evo/bin" "$1/etc/systemd/system" "$1/etc/evo" "$1/var/lib/evo"
    printf '#!/bin/sh\n' > "$1/opt/evo/bin/evo-device-audio"; chmod 0755 "$1/opt/evo/bin/evo-device-audio"
    : > "$1/etc/systemd/system/evo.service"
}
mk_installed "$full"
if upgrade_installed_check "$full" >/dev/null 2>&1; then ok "an installed tree passes the check"; else bad "an installed tree was refused"; fi

for gone in opt/evo/bin/evo-device-audio etc/systemd/system/evo.service etc/evo var/lib/evo; do
    r="$SCRATCH/gone-${gone//\//_}"
    mk_installed "$r"; rm -rf "${r:?}/$gone"
    out="$(upgrade_installed_check "$r" 2>&1)" && rc=0 || rc=$?
    if [[ "$rc" -ne 0 ]] && grep -q "/$gone" <<<"$out"; then
        ok "refused, and names it, when /$gone is missing"
    else
        bad "not refused (rc=$rc) with /$gone missing"
    fi
done
mkdir -p "$SCRATCH/empty"
out="$(upgrade_installed_check "$SCRATCH/empty" 2>&1)" && rc=0 || rc=$?
if [[ "$rc" -ne 0 ]] && grep -q 'Evo is not installed' <<<"$out" && grep -q -- '--mode=install' <<<"$out"; then
    ok "an empty host is refused and pointed at --mode=install"
else
    bad "an empty host was not refused properly (rc=$rc)"
fi
# A non-executable binary is not an installed steward.
r="$SCRATCH/noexec"; mk_installed "$r"; chmod 0644 "$r/opt/evo/bin/evo-device-audio"
if upgrade_installed_check "$r" >/dev/null 2>&1; then
    # root can execute-test a 0644 file as false only when no x bit is set anywhere; -x is exact
    if [[ "$(id -u)" -eq 0 ]]; then ok "(skipped as root: -x is true for root on a file with no x bit)"; else bad "a non-executable steward passed"; fi
else
    ok "a non-executable steward is not an installed steward"
fi

# End to end, from the shipped script: on a host with no Evo the real
# installer exits 1 with the refusal, before the tool step, which could
# install packages. Needs a user namespace (fake root) and no Evo here.
if [[ ! -e /opt/evo && ! -e /etc/evo && ! -e /var/lib/evo ]] && command -v unshare >/dev/null 2>&1 \
   && unshare -Ur true >/dev/null 2>&1; then
    out="$(EVO_INSTALL_ALLOW_GENERIC_HOSTNAME=1 unshare -Ur bash "$INSTALLER" --mode=upgrade 2>&1)" && rc=0 || rc=$?
    if [[ "$rc" -eq 1 ]] && grep -q 'Evo is not installed' <<<"$out" && ! grep -q 'required tool\|=== evo-install.sh ===' <<<"$out"; then
        ok "end to end: the real installer refuses an upgrade on a host with no Evo (exit 1, before the tool step and the banner)"
    else
        bad "end to end refusal wrong (rc=$rc): $(tail -4 <<<"$out")"
    fi
else
    ok "(skipped: this host has Evo paths, or no user namespace)"
fi

# The check sits after the root check and before the tool step.
l_root="$(grep -n 'must run as root' "$INSTALLER" | head -1 | cut -d: -f1)"
l_chk="$(grep -n '^    upgrade_installed_check "" || exit 1' "$INSTALLER" | head -1 | cut -d: -f1)"
l_tool="$(grep -n '^need_tool curl' "$INSTALLER" | head -1 | cut -d: -f1)"
if [[ -n "$l_root" && -n "$l_chk" && -n "$l_tool" && "$l_root" -lt "$l_chk" && "$l_chk" -lt "$l_tool" ]]; then
    ok "the installed check runs after the root check and before the tool step"
else
    bad "installed check misplaced (root=$l_root check=$l_chk tool=$l_tool)"
fi

# --- the dispatch: run it, with every host-touching call recorded -----------
MODE_DISPATCH="$(awk '/^# -------- Mode dispatch --------/{d=1} d&&/^    upgrade\)$/{on=1; next} on&&/^        ;;$/{exit} on{print}' "$INSTALLER")"
if [[ -z "$MODE_DISPATCH" ]]; then
    echo "FAIL  could not extract the upgrade dispatch" >&2
    exit 1
fi

TRACE="$SCRATCH/trace"
rec()  { printf '%s\n' "$1" >> "$TRACE"; }
mkstub() {  # name... -> a stub that records its own name
    local n
    for n in "$@"; do eval "$n() { rec '$n'; }"; done
}
mkforbidden() {
    local n
    for n in "$@"; do eval "$n() { rec 'FORBIDDEN:$n'; }"; done
}
reset_stubs() {
    : > "$TRACE"
    mkstub fetch_and_verify_bundle extract_bundle upgrade_os_packages ensure_system_packages \
           stop_prior_steward upgrade_ui_clear_stale place_opt_evo upgrade_ui_prune_releases \
           install_main_systemd_unit write_installed_record place_plugin_tool \
           start_operator_surface verify_post_condition verify_music_hashes_preserved
    snapshot_music_hashes() { rec snapshot_music_hashes; echo "deadbeef"; }
    mkstub invoke_bootstrap_placement
    mkforbidden wipe_full wipe_config wipe_user_data apply_packaged_conffiles stage_packaged_conffiles \
                vanilla_prepare keep_music_begin keep_music_set_aside_step keep_music_end_step \
                keep_music_take_aside keep_music_set_aside preflight_housekeeping \
                reset_mpd_curation_after_music_wipe unmount_under_evo_state restore_pre_evo_asound_conf \
                strip_evo_include_from_mpd_conf purge_evo_mpd_includes
}
run_dispatch() {
    reset_stubs
    (
        WORK_DIR="$SCRATCH/work"; BUNDLE_SHA256="abc"; MUSIC_HASH_PRE=""; KEEP_MUSIC=0
        eval "$MODE_DISPATCH"
    ) >/dev/null 2>&1
}
run_dispatch && ok "the upgrade dispatch runs to the end over the stubs" || bad "the upgrade dispatch failed over the stubs"

if grep -q '^FORBIDDEN:' "$TRACE"; then
    bad "the upgrade dispatch called what it must not: $(grep '^FORBIDDEN:' "$TRACE" | tr '\n' ' ')"
else
    ok "the upgrade dispatch calls no wipe, no packaged-configuration restore, no library aside, no housekeeping strip"
fi

want="snapshot_music_hashes
fetch_and_verify_bundle
extract_bundle
upgrade_os_packages
ensure_system_packages
stop_prior_steward
upgrade_ui_clear_stale
place_opt_evo
upgrade_ui_prune_releases
install_main_systemd_unit
invoke_bootstrap_placement
write_installed_record
place_plugin_tool
start_operator_surface
verify_post_condition
verify_music_hashes_preserved"
if [[ "$(<"$TRACE")" == "$want" ]]; then
    ok "the steps run in the written order: hash, fetch+verify, extract, OS upgrade, stop, replace /opt/evo, place, start+verify, hash again"
else
    bad "the step order differs; got: $(tr '\n' ',' < "$TRACE")"
fi

# The bundle is verified before the host changes: fetch and extract come
# before the OS upgrade and the stop. (Covered by the order above; this
# names the invariant on its own line so a reorder reads as this one.)
t="$(tr '\n' ' ' < "$TRACE")"
if [[ "$t" == *"fetch_and_verify_bundle extract_bundle upgrade_os_packages"* && "$t" == *"extract_bundle upgrade_os_packages ensure_system_packages stop_prior_steward"* ]]; then
    ok "a bundle that fails verification is reached before apt and before the steward stops"
else
    bad "the bundle is not verified before the host changes"
fi

# The shipped code, read as text: nothing in the upgrade dispatch removes.
if grep -qE 'rm -rf|rm -f|wipe_|packaged|keep_music|vanilla_prepare|preflight_housekeeping' <<<"$MODE_DISPATCH"; then
    bad "the upgrade dispatch text mentions a removal or a reinstall step"
else
    ok "the upgrade dispatch text names no removal, no wipe, no packaged-configuration step, no keep-music step"
fi

# --- the OS upgrade: update, then upgrade, keeping the operator's files -----
eval "$(fn_body upgrade_os_packages)"
APT_CALLS="$SCRATCH/apt.calls"
apt-get() { printf '%s\n' "$*" >> "$APT_CALLS"; return "${APT_RC_UPDATE:-0}"; }
: > "$APT_CALLS"; APT_RC_UPDATE=0
( upgrade_os_packages >/dev/null 2>&1 ) && rc=0 || rc=$?
calls="$(<"$APT_CALLS")"
if [[ "$rc" -eq 0 ]] && grep -q 'update' <<<"$calls" && grep -q 'upgrade' <<<"$calls" \
   && grep -q -- '--force-confold' <<<"$calls" && grep -q -- '--force-confdef' <<<"$calls"; then
    ok "OS upgrade: update, then upgrade with --force-confdef and --force-confold (the operator's files stay)"
else
    bad "OS upgrade call shape wrong (rc=$rc): $calls"
fi
if grep -q -- '--force-confnew\|install \|--reinstall\|remove\|purge\|dist-upgrade\|full-upgrade' <<<"$calls"; then
    bad "OS upgrade uses a verb that replaces or removes packages: $calls"
else
    ok "OS upgrade is a plain upgrade: no confnew, reinstall, remove, purge or full-upgrade"
fi
apt-get() { printf '%s\n' "$*" >> "$APT_CALLS"; case "$*" in *update*) return 100 ;; esac; return 0; }
: > "$APT_CALLS"
( upgrade_os_packages >/dev/null 2>&1 ) && rc=0 || rc=$?
if [[ "$rc" -eq 2 ]] && ! grep -q 'upgrade' "$APT_CALLS"; then
    ok "OS upgrade: a failed update exits 2 and does not go on to upgrade"
else
    bad "failed update: rc=$rc calls=$(<"$APT_CALLS")"
fi
apt-get() { printf '%s\n' "$*" >> "$APT_CALLS"; case "$*" in *upgrade*) return 100 ;; esac; return 0; }
: > "$APT_CALLS"
( upgrade_os_packages >/dev/null 2>&1 ) && rc=0 || rc=$?
[[ "$rc" -eq 4 ]] && ok "OS upgrade: a failed upgrade exits 4" || bad "failed upgrade: rc=$rc"
unset -f apt-get

# --- the UI: stale files go, the runtime's own four stay ---------------------
eval "$(fn_body upgrade_ui_clear_stale)"
eval "$(fn_body upgrade_ui_prune_releases)"
UPGRADE_UI_KEEP_RELEASES="$(grep -m1 '^UPGRADE_UI_KEEP_RELEASES=' "$INSTALLER" | cut -d= -f2)"

mk_ui() {  # $1 = root, $2 = release that current points at
    local ui="$1/opt/evo/ui" r
    mkdir -p "$ui/data" "$ui/logs" "$ui/assets" "$ui/releases"
    printf 'paired-browsers\n' > "$ui/data/state.json"
    printf 'log\n' > "$ui/logs/runtime.log"
    printf 'old\n' > "$ui/index.html"; printf 'old\n' > "$ui/assets/old-hash.js"; printf 'x\n' > "$ui/.stale-dotfile"
    for r in 20260101T000000Z 20260102T000000Z 20260103T000000Z 20260104T000000Z; do
        mkdir -p "$ui/releases/$r"; printf '%s\n' "$r" > "$ui/releases/$r/index.html"
    done
    ln -sfn "$ui/releases/$2" "$ui/current"
}
U="$SCRATCH/ui1"; mk_ui "$U" 20260104T000000Z
upgrade_ui_clear_stale "$U"
if [[ -s "$U/opt/evo/ui/data/state.json" && -s "$U/opt/evo/ui/logs/runtime.log" && -d "$U/opt/evo/ui/releases" && -L "$U/opt/evo/ui/current" ]]; then
    ok "UI clear: data, logs, releases and current are kept, with their content"
else
    bad "UI clear removed one of data, logs, releases, current"
fi
if [[ ! -e "$U/opt/evo/ui/index.html" && ! -e "$U/opt/evo/ui/assets" && ! -e "$U/opt/evo/ui/.stale-dotfile" ]]; then
    ok "UI clear: the previous top-level copy is gone (no stale file beside the new ones)"
else
    bad "UI clear left a stale top-level file"
fi
upgrade_ui_prune_releases "$U"
left="$(ls "$U/opt/evo/ui/releases" | tr '\n' ' ')"
if [[ "$left" == "20260103T000000Z 20260104T000000Z " ]]; then
    ok "UI prune: the newest two releases stay (the new one and the last known good)"
else
    bad "UI prune left: $left"
fi
U2="$SCRATCH/ui2"; mk_ui "$U2" 20260101T000000Z
upgrade_ui_prune_releases "$U2"
if [[ -d "$U2/opt/evo/ui/releases/20260101T000000Z" ]]; then
    ok "UI prune: the release current points at is never removed, even when it is the oldest"
else
    bad "UI prune removed the release current points at"
fi
mkdir -p "$SCRATCH/ui-none"
upgrade_ui_clear_stale "$SCRATCH/ui-none" && upgrade_ui_prune_releases "$SCRATCH/ui-none" \
    && ok "UI helpers do nothing, and do not fail, on a host with no UI tree" || bad "UI helpers failed with no UI tree"

# --- the shared placement removes no state ----------------------------------
PLACE="$(fn_body place_opt_evo)"
if grep -qE 'rm -rf[^|]*(/var/lib/evo|/etc/evo)' <<<"$PLACE"; then
    bad "place_opt_evo removes state under /var/lib/evo or /etc/evo"
else
    ok "place_opt_evo (the walk the upgrade shares) removes nothing under /var/lib/evo or /etc/evo"
fi
for fn in upgrade_os_packages upgrade_ui_clear_stale upgrade_ui_prune_releases; do
    if fn_body "$fn" | grep -qE '/var/lib/evo|/etc/evo|wipe_|keep_music|packaged'; then
        bad "$fn touches state or a reinstall step"
    else
        ok "$fn does not name /var/lib/evo, /etc/evo, a wipe, keep-music or packaged configuration"
    fi
done

# --- the post-condition reads the hash for this mode ------------------------
if grep -q '"${MODE}" == "upgrade" || "${KEEP_MUSIC}" == "1" \]\]; then' "$INSTALLER" \
   && [[ "$(grep -c '"${MODE}" == "upgrade"' "$INSTALLER")" -ge 4 ]]; then
    ok "the music hash is part of the verdict for upgrade (the banner and POST_OK)"
else
    bad "the music hash is not part of the verdict for upgrade"
fi

# --- the operator doc --------------------------------------------------------
if [[ -r "$DOC" ]]; then
    ROW="$(grep '^| *`upgrade`' "$DOC" || true)"
    if [[ -n "$ROW" ]] && grep -q -- '--mode=upgrade' <<<"$ROW"; then
        ok "doc: the mode table has an upgrade row with the one command"
    else
        bad "doc: no upgrade row with --mode=upgrade"
    fi
    if grep -qiE 'keep|stay' <<<"$ROW" && grep -qi 'music library' <<<"$ROW" && ! grep -qiE 'delet|wipe|not kept' <<<"$ROW"; then
        ok "doc: the upgrade row says state and the library stay and promises no wipe"
    else
        bad "doc: the upgrade row does not say what stays"
    fi
    if grep -q 'removes nothing under `/var/lib/evo` or `/etc/evo`' "$DOC" && grep -q 'upgrade. refuses it' "$DOC"; then
        ok "doc: upgrade removes nothing under /var/lib/evo or /etc/evo, and refuses --keep-music"
    else
        bad "doc: the removal and --keep-music statements are missing"
    fi
    if grep -q 'default plugin configuration files under `/etc/evo/plugins.d`' "$DOC" && grep -q 'only when they are absent' "$DOC" \
       && grep -q 'only when they$' "$INSTALLER"; then
        ok "doc and installer header: the plugin default files are written only when absent"
    else
        bad "doc or header does not say the plugin default files are written only when absent"
    fi
    if grep -q 'EVO_PRESERVE_MULTIROOM_TOML' <<<"$MODE_DISPATCH"; then
        bad "the upgrade dispatch sets EVO_PRESERVE_MULTIROOM_TOML, which keeps nothing when no multi-room role is given"
    else
        ok "the upgrade dispatch makes no preservation claim it cannot keep"
    fi
else
    bad "doc: INSTALL.md not readable"
fi

echo ""
echo "upgrade-in-place: ${PASS} passed, ${FAIL} failed"
[[ "$FAIL" -eq 0 ]]
