#!/usr/bin/env bash
# compose-distribution-from-pieces.sh — first-boot tarball from
# already-published piece slots. Does not cargo/cross/npm.
# Missing pin = fail closed.
#
# Usage:
#   EVO_PLUGIN_SIGNING_KEY=/path/to.pem \
#   scripts/release/compose-distribution-from-pieces.sh \
#     --target TRIPLE \
#     --artefacts-repo PATH \
#     --bundle-dir PATH \
#     [--pins PATH] \
#     [--cargo-version 0.1.13]

set -euo pipefail

TARGET=""
ARTEFACTS=""
BUNDLE_DIR=""
PINS=""
CARGO_VERSION=""

TRIPLES_OK=(
    x86_64-unknown-linux-gnu
    aarch64-unknown-linux-gnu
    armv7-unknown-linux-gnueabihf
)

log() { printf '[compose] %s\n' "$*" >&2; }
die() { printf '[compose] FAIL: %s\n' "$*" >&2; exit 3; }

while [[ $# -gt 0 ]]; do
    case "$1" in
        --target)          TARGET="$2"; shift 2 ;;
        --artefacts-repo)  ARTEFACTS="$2"; shift 2 ;;
        --bundle-dir)      BUNDLE_DIR="$2"; shift 2 ;;
        --pins)            PINS="$2"; shift 2 ;;
        --cargo-version)   CARGO_VERSION="$2"; shift 2 ;;
        *) die "unknown argument: $1" ;;
    esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
PINS="${PINS:-${SCRIPT_DIR}/piece-pins.toml}"

[[ -n "${TARGET}" && -n "${ARTEFACTS}" && -n "${BUNDLE_DIR}" ]] \
    || die "usage: --target --artefacts-repo --bundle-dir"
[[ -d "${ARTEFACTS}" ]] || die "artefacts repo missing: ${ARTEFACTS}"
[[ -f "${PINS}" ]] || die "pins file missing: ${PINS}"
[[ -n "${EVO_PLUGIN_SIGNING_KEY:-}" && -r "${EVO_PLUGIN_SIGNING_KEY}" ]] \
    || die "EVO_PLUGIN_SIGNING_KEY unset"

ok=0
for t in "${TRIPLES_OK[@]}"; do
    [[ "${t}" == "${TARGET}" ]] && ok=1
done
[[ "${ok}" -eq 1 ]] || die "unsupported target ${TARGET}"

if [[ -z "${CARGO_VERSION}" ]]; then
    CARGO_VERSION="$(awk -F'"' '/^version =/ {print $2; exit}' "${REPO_ROOT}/Cargo.toml")"
fi

pin() {
    local name="$1"
    awk -F'"' -v k="${name}" '$0 ~ "^"k" *=" {print $2; exit}' "${PINS}"
}

require_file() {
    [[ -f "$1" ]] || die "missing piece file: $1 (mint this piece before bake)"
}

unpack_tree() {
    local tgz="$1" dest="$2"
    require_file "${tgz}"
    local tmp
    tmp="$(mktemp -d -t evo-unpack-XXXXXX)"
    tar -xzf "${tgz}" -C "${tmp}"
    local top
    top="$(find "${tmp}" -mindepth 1 -maxdepth 1 -type d | head -1)"
    [[ -n "${top}" ]] || die "tree.tar.gz has no top-level directory: ${tgz}"
    mkdir -p "${dest}"
    cp -a "${top}/." "${dest}/"
    rm -rf "${tmp}"
}

STEWARD_VER="$(pin evo-device-audio)"
SHELL_VER="$(pin evo-ui-shell)"
RUNTIME_VER="$(pin evo-ui-runtime)"
KIOSK_VER="$(pin evo-kiosk)"
BOOT_VER="$(pin evo-device-boot)"
DIST_VER="$(pin evo-device-audio-dist)"
[[ -n "${STEWARD_VER}${SHELL_VER}${RUNTIME_VER}${KIOSK_VER}${BOOT_VER}${DIST_VER}" ]] \
    || die "piece-pins.toml is incomplete"

# shellcheck source=../../dist/scripts/lib/oop-plugins.sh
source "${REPO_ROOT}/dist/scripts/lib/oop-plugins.sh"

STAGE="$(mktemp -d -t evo-compose-XXXXXX)"
trap 'rm -rf "${STAGE}"' EXIT

log "target ${TARGET} workspace ${CARGO_VERSION}"
log "pins steward=${STEWARD_VER} ui-shell=${SHELL_VER} ui-runtime=${RUNTIME_VER} kiosk=${KIOSK_VER} boot=${BOOT_VER} dist=${DIST_VER}"

# Dist tree + plugin overlays
unpack_tree "${ARTEFACTS}/bundles/evo-device-audio-dist/${DIST_VER}/tree.tar.gz" "${STAGE}/_distpiece"
cp -a "${STAGE}/_distpiece/dist" "${STAGE}/dist"
# The frozen dist piece is a published snapshot. This repo's
# install primitives (bootstrap, the libs it sources, the
# files it hard-requires) move independently. Overlay them
# after unpack so a playground compose cannot ship a
# bootstrap the piece cannot satisfy. Not a remint: alsa/,
# plugins.d/, keys/, catalogue/, and systemd drop-ins stay
# the piece. See overlay-dist-install-surface.sh.
bash "${SCRIPT_DIR}/overlay-dist-install-surface.sh" \
    --repo-root "${REPO_ROOT}" --dest-dist "${STAGE}/dist"
if [[ -d "${STAGE}/_distpiece/plugin-overlays" ]]; then
    mkdir -p "${STAGE}/plugins"
    for ov in "${STAGE}/_distpiece/plugin-overlays"/*; do
        [[ -d "${ov}" ]] || continue
        name="$(basename "${ov}")"
        mkdir -p "${STAGE}/plugins/${name}"
        cp -a "${ov}/." "${STAGE}/plugins/${name}/"
    done
fi

# Steward
steward_src="${ARTEFACTS}/binaries/evo-device-audio/${STEWARD_VER}/${TARGET}/evo-device-audio"
require_file "${steward_src}"
mkdir -p "${STAGE}/bin"
install -m 0755 "${steward_src}" "${STAGE}/bin/evo-device-audio"
# The updater helper pair rides the same slot as the steward.
# install-updater.sh reads both from bin/ and exits 2 when either is
# absent; bootstrap.sh runs it after wipe-config has removed /etc/evo.
for helper in evo-apply-update evo-apply-update-worker; do
    helper_src="${ARTEFACTS}/binaries/evo-device-audio/${STEWARD_VER}/${TARGET}/${helper}"
    [[ -f "${helper_src}" ]] || die \
        "steward slot has no ${helper} (${helper_src}); install-updater.sh exits 2 without it"
    install -m 0755 "${helper_src}" "${STAGE}/bin/${helper}"
done

# Plugins (already signed). The slot key is the cut number,
# not the version inside manifest.oop.toml.
CUT_VER="$(tr -d ' \t\r\n' < "${REPO_ROOT}/CUT_VERSION" 2>/dev/null || true)"
[[ -n "${CUT_VER}" ]] || die "CUT_VERSION is missing or empty; plugin slots are keyed on the cut number"
[[ "${CUT_VER}" != v* ]] || die "CUT_VERSION must not carry a leading v (read: ${CUT_VER})"
# Each plugin bundle's own version and hashes are kept for the bundle
# manifest: the installer hands them to the updater's worker, which
# records the plugins it finds on the box unchanged.
PLUGIN_BUNDLE_RECORDS="$(mktemp -t evo-plug-records-XXXXXX)"
for entry in "${OOP_PLUGINS[@]}"; do
    IFS=':' read -r p_name _ _ _ <<< "${entry}"
    p_ver="${CUT_VER}"
    tgz="${ARTEFACTS}/bundles/${p_name}/${TARGET}/${p_name}-${p_ver}-${TARGET}.tar.gz"
    require_file "${tgz}"
    { echo ""; python3 "${SCRIPT_DIR}/plugin-bundle-record.py" "${p_name}" "${tgz}"; } \
        >> "${PLUGIN_BUNDLE_RECORDS}" \
        || die "cannot read the plugin bundle ${tgz}"
    tmp="$(mktemp -d -t evo-plug-XXXXXX)"
    tar -xzf "${tgz}" -C "${tmp}"
    top="$(find "${tmp}" -mindepth 1 -maxdepth 1 -type d | head -1)"
    mkdir -p "${STAGE}/plugins/${p_name}"
    cp -a "${top}/." "${STAGE}/plugins/${p_name}/"
    rm -rf "${tmp}"
    log "plugin ${p_name} ${p_ver}"
done

# UI shell
unpack_tree "${ARTEFACTS}/bundles/evo-ui-shell/${SHELL_VER}/tree.tar.gz" "${STAGE}/ui"
if [[ -f "${STAGE}/dist/ui-overlay/setup.html" ]]; then
    install -m 0644 "${STAGE}/dist/ui-overlay/setup.html" "${STAGE}/ui/setup.html"
fi

# UI runtime
rt="${ARTEFACTS}/binaries/evo-ui-runtime/${RUNTIME_VER}/${TARGET}/evo-ui-runtime"
unit="${ARTEFACTS}/binaries/evo-ui-runtime/${RUNTIME_VER}/${TARGET}/evo-ui.service.in"
require_file "${rt}"
require_file "${unit}"
mkdir -p "${STAGE}/ui-runtime"
install -m 0755 "${rt}" "${STAGE}/ui-runtime/evo-ui-runtime"
install -m 0644 "${unit}" "${STAGE}/ui-runtime/evo-ui.service.in"

# Boot (arch-independent)
unpack_tree "${ARTEFACTS}/bundles/evo-device-boot/${BOOT_VER}/tree.tar.gz" \
    "${STAGE}/layers/evo-device-boot"

# Kiosk: prefer per-target slot, else arch-independent
kiosk_tgz="${ARTEFACTS}/bundles/evo-kiosk/${KIOSK_VER}/${TARGET}/tree.tar.gz"
if [[ ! -f "${kiosk_tgz}" ]]; then
    kiosk_tgz="${ARTEFACTS}/bundles/evo-kiosk/${KIOSK_VER}/tree.tar.gz"
fi
unpack_tree "${kiosk_tgz}" "${STAGE}/layers/evo-kiosk-eng"

# The composed box must carry the kiosk program for the target it
# is composed for. bootstrap.sh selects layer mode only when
# layer/binaries/<triple>/evo-kiosk-browser is executable in the
# unpacked piece; with the program absent it falls back to cargo
# mode and apt-installs a toolchain plus the GTK4/WebKit dev set
# to build the browser on the tester's device. A published box
# that lands in that branch is the brick.
#
# The piece is minted with the program by the kiosk train
# (cross-build.sh then stage-kiosk-piece.sh). Compose does not
# build and does not substitute: one check per composed target,
# and no program means no bundle.
KIOSK_PROGRAM="${STAGE}/layers/evo-kiosk-eng/layer/binaries/${TARGET}/evo-kiosk-browser"
[[ -e "${KIOSK_PROGRAM}" ]] || die \
    "kiosk piece ${KIOSK_VER} carries no program for ${TARGET}: layer/binaries/${TARGET}/evo-kiosk-browser is absent. Mint the piece with the kiosk train (scripts/release/cross-build.sh then scripts/release/stage-kiosk-piece.sh); compose will not build it and will not ship a box that falls back to cargo mode."
[[ -f "${KIOSK_PROGRAM}" ]] || die \
    "kiosk program for ${TARGET} is not a regular file: layer/binaries/${TARGET}/evo-kiosk-browser"
[[ -x "${KIOSK_PROGRAM}" ]] || die \
    "kiosk program for ${TARGET} is not executable: layer/binaries/${TARGET}/evo-kiosk-browser (mode $(stat -c %a "${KIOSK_PROGRAM}"))"
[[ -s "${KIOSK_PROGRAM}" ]] || die \
    "kiosk program for ${TARGET} is empty: layer/binaries/${TARGET}/evo-kiosk-browser"
log "kiosk program ${TARGET} present ($(wc -c < "${KIOSK_PROGRAM}") bytes)"
[[ -f "${STAGE}/dist/systemd/evo.service" ]] || die \
    "composed tree has no dist/systemd/evo.service; install_main_systemd_unit cannot place the unit"
[[ -f "${STAGE}/dist/scripts/lib/chown-tree-same-fs.sh" ]] || die \
    "composed tree has no dist/scripts/lib/chown-tree-same-fs.sh; bootstrap will chown a live adopt"
[[ -f "${STAGE}/dist/scripts/lib/chown-tenant-state-trees.sh" ]] || die \
    "composed tree has no dist/scripts/lib/chown-tenant-state-trees.sh; kiosk mkdir stays root-owned"
[[ -x "${STAGE}/dist/bin/evo-rtc-wake" ]] || die \
    "composed tree has no dist/bin/evo-rtc-wake; bootstrap Step 1h exits 2"
[[ -f "${STAGE}/dist/sudoers.d/evo-rtc-wake.in" ]] || die \
    "composed tree has no dist/sudoers.d/evo-rtc-wake.in; bootstrap Step 1h exits 2"
[[ -x "${STAGE}/dist/bin/evo-set-timezone" ]] || die \
    "composed tree has no dist/bin/evo-set-timezone; bootstrap Step 1h.t exits 2"
[[ -f "${STAGE}/dist/sudoers.d/evo-set-timezone.in" ]] || die \
    "composed tree has no dist/sudoers.d/evo-set-timezone.in; bootstrap Step 1h.t exits 2"
if grep -qE 'chown[[:space:]]+-R[[:space:]]+"\$SERVICE_USER:\$SERVICE_USER"[[:space:]]+/var/lib/evo' \
        "${STAGE}/dist/scripts/bootstrap.sh"; then
    die "composed bootstrap still recursively chowns /var/lib/evo"
fi
grep -q 'chown_tree_same_fs /var/lib/evo' "${STAGE}/dist/scripts/bootstrap.sh" \
    || die "composed bootstrap does not call chown_tree_same_fs"
grep -q 'chown_tenant_state_trees' "${STAGE}/dist/scripts/bootstrap.sh" \
    || die "composed bootstrap does not tenant-own kiosk state trees after layer installers"
log "evo.service present ($(wc -c < "${STAGE}/dist/systemd/evo.service") bytes)"
log "install surface overlaid (bootstrap, chown lib, rtc-wake, set-timezone, NM drop-in, updater)"

{
    echo "schema_version = 1"
    echo "bundle_kind = \"evo-device-audio\""
    echo "version = \"${CARGO_VERSION}\""
    # The release the installer keeps on the box: the cut, never
    # the Cargo version above.
    echo "release = \"${CUT_VER}\""
    echo "architecture = \"${TARGET}\""
    echo "composed_from_pieces = true"
    echo "built_at_utc = \"$(date -u +%Y-%m-%dT%H:%M:%SZ)\""
    echo ""
    echo "[plugins]"
    for entry in "${OOP_PLUGINS[@]}"; do
        IFS=':' read -r p_name _ _ _ <<< "${entry}"
        # Quoted: a plugin name has dots, and as a bare key one name
        # that begins another ("…network", "…network.shares") would
        # make the document invalid TOML.
        echo "\"${p_name}\" = true"
    done
    # One [plugin_bundles."<name>"] table per plugin bundle composed in.
    cat "${PLUGIN_BUNDLE_RECORDS}"
} > "${STAGE}/bundle-manifest.toml"
rm -f "${PLUGIN_BUNDLE_RECORDS}"
# The updater's worker parses this document whole.
python3 -c 'import sys, tomllib; tomllib.load(open(sys.argv[1], "rb"))' \
    "${STAGE}/bundle-manifest.toml" \
    || die "the composed bundle-manifest.toml is not valid TOML"

# Not skippable: no environment flag reaches this check. A tree that
# lacks a path the installer exits on is not packaged.
"${REPO_ROOT}/scripts/release/check-staged-tree.sh" \
    --root "${STAGE}" --target "${TARGET}" \
    || die "composed tree is missing paths the installer exits on"

mkdir -p "${BUNDLE_DIR}"
BUNDLE_BASE="evo-device-audio-${TARGET}-${CARGO_VERSION}"
BUNDLE_TGZ="${BUNDLE_DIR}/${BUNDLE_BASE}.tar.gz"
BUNDLE_SIG="${BUNDLE_TGZ}.sig"

tar -C "${STAGE}" \
    --sort=name \
    --mtime='2026-01-01 00:00:00 UTC' \
    --owner=0 --group=0 --numeric-owner \
    -czf "${BUNDLE_TGZ}" \
    .
openssl pkeyutl -sign \
    -inkey "${EVO_PLUGIN_SIGNING_KEY}" -rawin \
    -in "${BUNDLE_TGZ}" \
    -out "${BUNDLE_SIG}"

log "wrote ${BUNDLE_TGZ} ($(wc -c < "${BUNDLE_TGZ}") bytes)"
