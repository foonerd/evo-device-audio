#!/usr/bin/env bash
# installer-pre-wipe-check.test.sh — evo-install.sh refuses a short bundle
# before any mode removes anything.
#
# The class this exists for: wipe-config (and reinstall) delete /opt/evo and
# /etc/evo, and only afterwards does bootstrap.sh read the extracted tree
# and exit 2 on a path the bundle lacks. The v0.1.13.5 bundles lacked seven
# paths, so the install removed a working box and stopped. The installer now
# runs the bundle's own check-staged-tree.sh against the extracted tree, in
# extract_bundle, ahead of every wipe.
#
# Three layers, so the proof does not rest on one technique:
#   1. the shipped verify_staged_tree_complete is extracted and driven on
#      fixture trees (no root needed);
#   2. the dispatch order is read from the shipped script: every mode that
#      removes anything extracts, and so checks, first;
#   3. where unprivileged user namespaces exist, the whole installer is run
#      with a short, correctly signed bundle served from file://. It must
#      exit 4 at the extract step and never reach the wipe step. The
#      namespace maps root onto this user, so even a regression cannot touch
#      the host's /etc or /opt.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
INSTALLER="$REPO_ROOT/dist/scripts/evo-install.sh"
CHECKER="$REPO_ROOT/scripts/release/check-staged-tree.sh"
VERDICT_LIB="$REPO_ROOT/dist/scripts/lib/plugin-admission-verdict.sh"

PASS=0
FAIL=0
SKIP=0
pass() { echo "PASS  $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }
skip() { echo "SKIP  $*"; SKIP=$((SKIP + 1)); }

WORK="$(mktemp -d)"
cleanup() { rm -rf "${WORK:?}"; }
trap cleanup EXIT

case "$(uname -m)" in
    x86_64)  ARCH="x86_64-unknown-linux-gnu" ;;
    aarch64) ARCH="aarch64-unknown-linux-gnu" ;;
    armv7l)  ARCH="armv7-unknown-linux-gnueabihf" ;;
    *) echo "SKIP  no installer architecture for $(uname -m)"; exit 0 ;;
esac

mapfile -t REQUIRED < <(bash "$CHECKER" --print-required)
mapfile -t EXEC < <(bash "$CHECKER" --print-exec)
BROWSER="layers/evo-kiosk-eng/layer/binaries/${ARCH}/evo-kiosk-browser"

is_exec() {
    local p="$1" e
    for e in "${EXEC[@]}" "$BROWSER"; do [[ "$e" == "$p" ]] && return 0; done
    return 1
}

make_full_tree() {
    local root="$1" p
    mkdir -p "$root"
    for p in "${REQUIRED[@]}" "$BROWSER"; do
        mkdir -p "$root/$(dirname "$p")"
        printf 'x\n' > "$root/$p"
        if is_exec "$p"; then chmod 0755 "$root/$p"; else chmod 0644 "$root/$p"; fi
    done
    # The two files the installer runs from the bundle are the real ones.
    install -m 0755 "$CHECKER" "$root/dist/scripts/check-staged-tree.sh"
    install -m 0644 "$VERDICT_LIB" "$root/dist/scripts/lib/plugin-admission-verdict.sh"
}

FN="$(awk '/^verify_staged_tree_complete\(\) \{$/ { on = 1 } on { print } on && /^\}$/ { exit }' "$INSTALLER")"
if [[ -z "$FN" ]]; then
    echo "FAIL  could not extract verify_staged_tree_complete from $INSTALLER" >&2
    exit 1
fi

# Layer 1: the shipped function on fixture trees.
# `exit 4` inside the function ends the subshell, so rc is read from $?.
fn_status() {
    local stage="$1"; shift
    local out rc=0
    out="$(
        STAGE_DIR="$stage" ARCH="$ARCH" bash -c '
            UI_RUNTIME_IN_BUNDLE=0; KIOSK_INSTALLER_IN_BUNDLE=0
            eval "$1"
            verify_staged_tree_complete
            echo "ui=$UI_RUNTIME_IN_BUNDLE kiosk=$KIOSK_INSTALLER_IN_BUNDLE"
        ' _ "$FN" 2>&1
    )" || rc=$?
    printf '%s\nrc=%s\n' "$out" "$rc"
}

FULL="$WORK/full"
make_full_tree "$FULL"
out="$(fn_status "$FULL")"
if [[ "$out" == *"rc=0"* && "$out" == *"ui=1 kiosk=1"* ]]; then
    pass "a complete tree is accepted and the UI and kiosk parts are recorded"
else
    fail "a complete tree was refused or not recorded: $out"
fi

SEVEN=(
    dist/networkmanager.conf.d/evo-ap-vif.conf
    dist/scripts/install-updater.sh
    bin/evo-apply-update
    bin/evo-apply-update-worker
    dist/systemd/evo-apply-update@.service
    dist/etc-updater/allow.toml
    dist/etc-updater/updater.toml
)
n=0
for p in "${SEVEN[@]}" ui/index.html layers/evo-kiosk-eng/scripts/install/install.sh \
    dist/scripts/check-staged-tree.sh dist/scripts/lib/plugin-admission-verdict.sh; do
    n=$((n + 1))
    T="$WORK/short$n"
    cp -a "$FULL" "$T"
    rm "${T:?}/${p:?}"
    out="$(fn_status "$T")"
    if [[ "$out" == *"rc=4"* && "$out" == *"nothing has been removed"* ]]; then
        pass "bundle without $p is refused (exit 4) and says nothing was removed"
    else
        fail "bundle without $p: $out"
    fi
    rm -rf "${T:?}"
done

# The environment flags that skip a step on a box do not excuse a short bundle.
T="$WORK/flags"; cp -a "$FULL" "$T"
rm "${T:?}/dist/networkmanager.conf.d/evo-ap-vif.conf" "${T:?}/bin/evo-apply-update"
out="$(EVO_INSTALL_NETWORK_AP_VIF_CONF=0 EVO_INSTALL_UPDATER=0 fn_status "$T")"
if [[ "$out" == *"rc=4"* ]]; then
    pass "EVO_INSTALL_UPDATER=0 / EVO_INSTALL_NETWORK_AP_VIF_CONF=0 do not excuse a short bundle"
else
    fail "flags changed the verdict: $out"
fi

# The shipped function reads no skip flag.
if ! grep -vE '^[[:space:]]*#' <<<"$FN" | grep -qE 'EVO_INSTALL_|EVO_BUNDLE_SKIP'; then
    pass "verify_staged_tree_complete reads no skip flag"
else
    fail "verify_staged_tree_complete reads a skip flag"
fi

# Layer 2: ordering, read from the shipped dispatch. Each mode that removes
# anything must have extracted (and so checked) on an earlier line.
dispatch="$(awk '/^# -------- Mode dispatch --------$/ { on = 1 } on { print }' "$INSTALLER")"
check_order() {
    local mode="$1" remover="$2" block ex rm_line
    block="$(awk -v m="$mode" '$0 ~ "^    " m "\\)$" { on = 1; next } on && /^        ;;$/ { exit } on { print }' <<<"$dispatch")"
    ex="$(grep -n 'extract_bundle' <<<"$block" | head -1 | cut -d: -f1)"
    rm_line="$(grep -n "$remover" <<<"$block" | head -1 | cut -d: -f1)"
    if [[ -n "$ex" && -n "$rm_line" && "$ex" -lt "$rm_line" ]]; then
        pass "mode $mode extracts (and checks) before $remover"
    else
        fail "mode $mode: extract_bundle line=${ex:-none}, $remover line=${rm_line:-none}"
    fi
}
check_order wipe-config wipe_config
check_order reinstall wipe_full
check_order wipe-user-data wipe_user_data
if awk '/^extract_bundle\(\) \{$/ { on = 1 } on { print } on && /^\}$/ { exit }' "$INSTALLER" \
    | grep -q '^    verify_staged_tree_complete$'; then
    pass "extract_bundle calls verify_staged_tree_complete"
else
    fail "extract_bundle does not call verify_staged_tree_complete"
fi

# Layer 3: the whole installer, short signed bundle, user namespace.
if ! command -v unshare >/dev/null 2>&1 || ! unshare -Ur true >/dev/null 2>&1; then
    skip "unprivileged user namespaces are not available; end-to-end refusal not run"
else
    KEY="$WORK/key.pem"
    PUB="$WORK/pub.pem"
    openssl genpkey -algorithm ed25519 -out "$KEY" >/dev/null 2>&1
    openssl pkey -in "$KEY" -pubout -out "$PUB" >/dev/null 2>&1
    SRV="$WORK/srv"
    mkdir -p "$SRV"

    serve_bundle() {
        local tree="$1" name="evo-device-audio-${ARCH}-e2e.tar.gz"
        tar -C "$tree" --owner=0 --group=0 --numeric-owner -czf "$SRV/$name" .
        openssl pkeyutl -sign -inkey "$KEY" -rawin -in "$SRV/$name" -out "$SRV/$name.sig"
    }
    status_of() { sed -n 's/^.*INSTALLER_RC=\([0-9]*\)$/\1/p' <<<"$1" | tail -1; }
    run_installer_rc() {
        local mode="$1"; shift
        local out rc=0
        out="$(env "$@" EVO_INSTALL_ALLOW_GENERIC_HOSTNAME=1 EVO_SERVICE_USER="$(id -un)" \
            EVO_BUNDLE_VERSION=e2e EVO_BUNDLE_URL_BASE="file://$SRV" \
            EVO_BUNDLE_TRUST_ROOT_PEM="$(cat "$PUB")" \
            unshare -Ur bash "$INSTALLER" "--mode=$mode" 2>&1)" || rc=$?
        printf '%s\nINSTALLER_RC=%s\n' "$out" "$rc"
    }

    SHORT="$WORK/e2e-short"
    cp -a "$FULL" "$SHORT"
    rm "${SHORT:?}/dist/networkmanager.conf.d/evo-ap-vif.conf" \
       "${SHORT:?}/dist/scripts/install-updater.sh" \
       "${SHORT:?}/bin/evo-apply-update" \
       "${SHORT:?}/bin/evo-apply-update-worker" \
       "${SHORT:?}/dist/systemd/evo-apply-update@.service" \
       "${SHORT:?}/dist/etc-updater/allow.toml" \
       "${SHORT:?}/dist/etc-updater/updater.toml"
    serve_bundle "$SHORT"

    for mode in wipe-config reinstall wipe-user-data; do
        out="$(run_installer_rc "$mode")"
        rc="$(status_of "$out")"
        if [[ "$rc" == "4" ]] \
            && grep -q 'MISSING dist/networkmanager.conf.d/evo-ap-vif.conf' <<<"$out" \
            && grep -q 'nothing has been removed from this box' <<<"$out" \
            && ! grep -qE 'CONFIG WIPE|FULL WIPE|USER-DATA VACUUM|system packages' <<<"$out"; then
            pass "end to end, --mode=$mode: a bundle missing the seven paths exits 4 before any wipe step"
        else
            fail "end to end, --mode=$mode: rc=$rc; $(tail -12 <<<"$out")"
        fi
    done

    out="$(run_installer_rc wipe-config EVO_INSTALL_UPDATER=0 EVO_INSTALL_NETWORK_AP_VIF_CONF=0)"
    rc="$(status_of "$out")"
    if [[ "$rc" == "4" ]] && ! grep -q 'CONFIG WIPE' <<<"$out"; then
        pass "end to end: the skip flags do not get a short bundle past the check"
    else
        fail "end to end with skip flags: rc=$rc; $(tail -8 <<<"$out")"
    fi

    NOCHK="$WORK/e2e-nochecker"
    cp -a "$FULL" "$NOCHK"
    rm "${NOCHK:?}/dist/scripts/check-staged-tree.sh"
    serve_bundle "$NOCHK"
    out="$(run_installer_rc wipe-config)"
    rc="$(status_of "$out")"
    if [[ "$rc" == "4" ]] \
        && grep -q 'carries no dist/scripts/check-staged-tree.sh' <<<"$out" \
        && ! grep -q 'CONFIG WIPE' <<<"$out"; then
        pass "end to end: a bundle with no checker is refused, not waved through"
    else
        fail "end to end, no checker: rc=$rc; $(tail -8 <<<"$out")"
    fi
fi

echo "summary: $PASS passed, $FAIL failed, $SKIP skipped"
[[ "$FAIL" -eq 0 ]]
