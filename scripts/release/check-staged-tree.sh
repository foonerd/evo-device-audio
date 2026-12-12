#!/usr/bin/env bash
# check-staged-tree.sh — refuse a staged bundle tree that is missing a
# path the installer exits on.
#
# The installer is destructive before it is selective: wipe-config removes
# /opt/evo and /etc/evo (step 5) and only then does bootstrap.sh and
# install-updater.sh read the staged tree (step 7). A bundle that lacks a
# path they treat as fatal therefore wipes a box and then stops. The
# installer also reports a unit it did not place as "absent", which it counts
# as a pass, so a tree without the UI shell or the kiosk installer installs
# green and serves nothing. This check is the earlier line: it runs on the
# staged tree before the tarball is made, and a short tree is not packaged.
#
# Usage:
#   check-staged-tree.sh --root STAGED_ROOT [--target TRIPLE]
#   check-staged-tree.sh --print-required     one bundle-root path per line
#   check-staged-tree.sh --print-exec         the required paths that must be executable
#   check-staged-tree.sh --print-soft         paths that only warn or skip
#
# STAGED_ROOT is the bundle root: the directory that holds bundle-manifest.toml,
# bin/, dist/, plugins/, ui/, ui-runtime/ and layers/.
# With --target the kiosk browser for that triple is required too.
#
# Exit codes:
#   0 — every required path is present (non-empty; executable where listed).
#   1 — at least one required path is absent; each is named on stderr.
#   2 — usage.
#
# There is no environment switch. EVO_INSTALL_UPDATER=0 and
# EVO_INSTALL_NETWORK_AP_VIF_CONF=0 skip a step on a box; they do not make a
# bundle that lacks those files shippable, so this script does not read them.
#
# The installer runs the copy of this script that travels in the bundle
# (dist/scripts/check-staged-tree.sh) against the extracted tree before
# wipe_config. The bundle states its own requirements, and a bundle that
# lacks the script is refused.
#
# The lists below are pinned by dist/scripts/tests/staged-tree-check.test.sh:
# every path that bootstrap.sh, install-updater.sh and evo-install.sh read
# from the staged tree must be in REQUIRED or SOFT, so a new reader cannot
# land without a decision about its path.

set -euo pipefail

# mode|path (bundle root)|reader and what a missing file does
#   f = regular, non-empty    x = regular, non-empty, executable
REQUIRED=(
    "f|bundle-manifest.toml|evo-install.sh extract_bundle, exit 4"
    "x|bin/evo-device-audio|evo-install.sh extract_bundle, exit 4"
    "x|bin/evo-apply-update|install-updater.sh, exit 2"
    "x|bin/evo-apply-update-worker|install-updater.sh, exit 2"

    "f|dist/scripts/bootstrap.sh|evo-install.sh invoke_bootstrap_placement"
    "f|dist/scripts/install-updater.sh|bootstrap.sh updater step, bash exits 127"
    "f|dist/scripts/check-staged-tree.sh|evo-install.sh runs it before wipe_config; a bundle without it is refused"
    "f|dist/scripts/lib/plugin-admission-verdict.sh|evo-install.sh post-condition admission verdict"
    "f|dist/scripts/lib/chown-tree-same-fs.sh|bootstrap.sh sources it, exit 1"
    "f|dist/scripts/lib/chown-tenant-state-trees.sh|bootstrap.sh sources it, exit 1"
    "f|dist/scripts/lib/detect-audio-card.sh|bootstrap.sh sources it, exit 1"
    "f|dist/scripts/lib/unwind-half-placed-unit.sh|evo-install.sh failure unwind"

    "f|dist/networkmanager.conf.d/evo-ap-vif.conf|bootstrap.sh step 1b1, exit 2"

    "x|dist/bin/evo-captive-probe|bootstrap.sh, exit 2"
    "x|dist/bin/evo-rtc-wake|bootstrap.sh step 1h, exit 2"
    "x|dist/bin/evo-set-timezone|bootstrap.sh step 1h.t, exit 2"

    "f|dist/sudoers.d/evo-mpd-restart.in|bootstrap.sh, exit 2"
    "f|dist/sudoers.d/evo-network-nm.in|bootstrap.sh, exit 2"
    "f|dist/sudoers.d/evo-network-captive.in|bootstrap.sh, exit 2"
    "f|dist/sudoers.d/evo-hardware-audio.in|bootstrap.sh, exit 2"
    "f|dist/sudoers.d/evo-system-power.in|bootstrap.sh, exit 2"
    "f|dist/sudoers.d/evo-system-kiosk.in|bootstrap.sh, exit 2"
    "f|dist/sudoers.d/evo-rtc-wake.in|bootstrap.sh step 1h, exit 2"
    "f|dist/sudoers.d/evo-set-timezone.in|bootstrap.sh step 1h.t, exit 2"
    "f|dist/sudoers.d/evo-apply-update.in|install-updater.sh, exit 2"

    "f|dist/systemd/evo.service|evo-install.sh install_main_systemd_unit"
    "f|dist/systemd/evo-apply-update@.service|install-updater.sh, exit 2"
    "f|dist/systemd/evo.service.d/exec-start.conf|bootstrap.sh install under set -e, exit 1"
    "f|dist/systemd/evo.service.d/state-dir-mode.conf|bootstrap.sh install under set -e, exit 1"
    "f|dist/systemd/evo.service.d/mpd-restart-privileges.conf|bootstrap.sh install under set -e, exit 1"
    "f|dist/systemd/evo.service.d/samba-server-privileges.conf|bootstrap.sh install under set -e, exit 1"
    "f|dist/systemd/evo.service.d/hardware-audio-privileges.conf|bootstrap.sh install under set -e, exit 1"
    "f|dist/systemd/evo.service.d/https.conf|bootstrap.sh install under set -e, exit 1"
    "f|dist/systemd/evo.service.d/asound-dropin-write.conf|bootstrap.sh install under set -e, exit 1"
    "f|dist/systemd/evo.service.d/shutdown-ordering.conf|bootstrap.sh install under set -e, exit 1"

    "f|dist/etc-updater/allow.toml|install-updater.sh, exit 2"
    "f|dist/etc-updater/updater.toml|install-updater.sh, exit 2"
    "f|dist/etc-evo/client_acl.toml|bootstrap.sh, exit 2"
    "f|dist/plugins.d/org.evoframework.multiroom.evo-native.toml.in|bootstrap.sh, exit 2"
    "f|dist/catalogue/audio-rack.toml|bootstrap.sh and evo-install.sh, exit 2"
    "f|dist/alsa/asound.conf|bootstrap.sh, exit 2"
    "f|dist/keys/commons-plugin-signing-public.pem|install-updater.sh exit 2; bootstrap.sh warns and no plugin admits"
    "f|dist/keys/commons-plugin-signing-public.meta.toml|install-updater.sh exit 2; bootstrap.sh warns and no plugin admits"

    "f|plugins/org.evoframework.network.shares/dist/sudoers.d/evo-network-shares.in|bootstrap.sh, exit 2"
    "x|plugins/org.evoframework.network.smb-server/dist/bin/evo-smb-user-sync|bootstrap.sh, exit 2"
    "f|plugins/org.evoframework.network.smb-server/dist/sudoers.d/evo-samba-server.in|bootstrap.sh, exit 2"
    "x|plugins/org.evoframework.storage.usb/dist/bin/evo-usb-mount|bootstrap.sh, exit 2"
    "f|plugins/org.evoframework.storage.usb/dist/sudoers.d/evo-storage-usb.in|bootstrap.sh, exit 2"

    # The installer reports a unit it did not place as "absent" and counts
    # that as a pass. These are what places evo-ui and evo-kiosk.
    "f|ui/index.html|evo-ui serves nothing; installer reports it absent, a pass"
    "x|ui-runtime/evo-ui-runtime|evo-ui.service is not placed; installer reports it absent, a pass"
    "f|ui-runtime/evo-ui.service.in|evo-ui.service is not placed; installer reports it absent, a pass"
    "x|layers/evo-kiosk-eng/scripts/install/install.sh|kiosk layer skipped with a message; installer reports it absent, a pass"
)

# Read from the staged tree, but absent means a warning, a skip or a fallback,
# not an exit. Listed so the reader pin sees a decision for each.
SOFT=(
    "plugins/org.evoframework.hardware.audio-config/data/import/volumio-dacs.json"
    "dist/systemd/evo.service.d/session-trust.conf"
    "dist/plugins.d/org.evoframework.network.toml"
    "dist/plugins.d/org.evoframework.artwork.online.toml"
    "dist/plugins.d/org.evoframework.multiroom.evo-native.toml"
    "dist/mpd/evo-fragment.conf"
    "dist/alsa/silent-probe.wav"
    "layers/evo-device-boot/scripts/install.sh"
)

ROOT=""
TARGET=""

usage() {
    echo "usage: check-staged-tree.sh --root STAGED_ROOT [--target TRIPLE]" >&2
    echo "       check-staged-tree.sh --print-required | --print-exec | --print-soft" >&2
    exit 2
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --root)           ROOT="${2:-}"; shift 2 || usage ;;
        --target)         TARGET="${2:-}"; shift 2 || usage ;;
        --print-required)
            for entry in "${REQUIRED[@]}"; do
                entry="${entry#*|}"
                echo "${entry%%|*}"
            done
            exit 0
            ;;
        --print-exec)
            for entry in "${REQUIRED[@]}"; do
                [[ "${entry%%|*}" == "x" ]] || continue
                entry="${entry#*|}"
                echo "${entry%%|*}"
            done
            exit 0
            ;;
        --print-soft)
            printf '%s\n' "${SOFT[@]}"
            exit 0
            ;;
        *) usage ;;
    esac
done

[[ -n "${ROOT}" ]] || usage
[[ -d "${ROOT}" ]] || { echo "check-staged-tree: not a directory: ${ROOT}" >&2; exit 2; }

if [[ -n "${TARGET}" ]]; then
    REQUIRED+=("x|layers/evo-kiosk-eng/layer/binaries/${TARGET}/evo-kiosk-browser|bootstrap.sh kiosk step; absent falls back to a cargo build on the box")
fi

missing=0
for entry in "${REQUIRED[@]}"; do
    mode="${entry%%|*}"
    rest="${entry#*|}"
    path="${rest%%|*}"
    reader="${rest#*|}"
    full="${ROOT}/${path}"
    if [[ ! -f "${full}" ]]; then
        echo "check-staged-tree: MISSING ${path}  (${reader})" >&2
        missing=$((missing + 1))
    elif [[ ! -s "${full}" ]]; then
        echo "check-staged-tree: EMPTY ${path}  (${reader})" >&2
        missing=$((missing + 1))
    elif [[ "${mode}" == "x" && ! -x "${full}" ]]; then
        echo "check-staged-tree: NOT EXECUTABLE ${path}  (${reader})" >&2
        missing=$((missing + 1))
    fi
done

if [[ "${missing}" -ne 0 ]]; then
    echo "check-staged-tree: ${missing} required path(s) absent from ${ROOT}; this tree would wipe a box and then stop" >&2
    exit 1
fi
echo "check-staged-tree: ok (${#REQUIRED[@]} required paths present in ${ROOT})"
