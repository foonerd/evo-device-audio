#!/usr/bin/env bash
# deploy-distribution.sh — cross-build the evo-device-audio
# steward for a target architecture, ship it to the target host,
# restart the unit, and verify the boot trace.
#
# Before it builds or stops anything it runs the installer's package
# step on the target (step 0.5): every program and unit the shipped
# plugins declare is installed and enabled there, or the deploy stops
# naming what could not be.
#
# Idempotent in shape: re-running re-builds + re-ships + restarts
# cleanly. The previous binary is preserved as
# `evo-device-audio.prev` for single-step rollback after deploy.
#
# Prerequisites on the target host:
#   - `prototype-install.sh` (framework-tier base install) has
#     run; `/etc/evo/`, `/opt/evo/`, the trust keys + the
#     framework's systemd unit are in place.
#   - `bootstrap.sh` (distribution-tier install) has run;
#     `/etc/sudoers.d/evo-*`, `/etc/systemd/system/evo.service.d/`
#     drop-ins (including `exec-start.conf` that overrides the
#     framework `ExecStart` to point at `evo-device-audio`), and
#     `/etc/evo/plugins.d/` configs are in place.
#   - The target reaches raw.githubusercontent.com and has
#     curl and openssl. `/opt/evo/bin/evo-plugin-tool` is fetched
#     there from the signed 0.1.13.0 slot on the artefacts plane
#     and verified against
#     `/etc/evo/trust.d/commons-plugin-signing-public.pem`, by
#     the installer's `place_plugin_tool` run through
#     `sudo -n bash`.
#
# Prerequisites on the dev box:
#   - `cross` (https://github.com/cross-rs/cross) installed
#     OR the host's stable toolchain + matching cross-link
#     blocks in `.cargo/config.toml` (the rig's existing setup).
#   - SSH access to the target as the operator-configured
#     service user.
#
# Usage:
#
#   scripts/deploy-distribution.sh <TARGET_HOST> <TARGET_USER> <TARGET_TRIPLE>
#
#   All three arguments are required; the script does not bake
#   in defaults to avoid accidentally deploying to a previously-
#   used host.
#
#   TARGET_HOST   — IP or hostname of the target reachable via
#                   ssh from the dev box.
#   TARGET_USER   — operator-configured service user on the
#                   target (matches the user `bootstrap.sh`
#                   resolved at install time).
#   TARGET_TRIPLE — Rust target triple; the compiled binary's
#                   architecture must match the target's CPU
#                   family. Common values:
#                     aarch64-unknown-linux-gnu  (64-bit ARM)
#                     x86_64-unknown-linux-gnu   (64-bit x86)
#                     armv7-unknown-linux-gnueabihf  (32-bit ARM)
#
# Exit codes:
#   0 — build + deploy + restart + smoke succeeded; service active.
#   1 — operator error (wrong invocation, ssh refused, missing
#       prerequisite on target or on this dev box).
#   2 — build error (cross build failed; previous deploy untouched).
#   3 — deploy error (scp / install failed; previous binary remains).
#   4 — verify error (service did not become active within budget,
#       or a shipped plugin was refused at admission or never
#       admitted).
#   5 — track_detail smoke gate refused the deploy; `.prev` binary
#       has been restored on the target and evo restarted so no
#       half-landed protocol work sits on a listening device.

set -euo pipefail

if [[ $# -lt 3 ]]; then
    echo "usage: $0 <target-host> <target-user> <target-triple>" >&2
    echo "example: $0 host.lan <service-user> aarch64-unknown-linux-gnu" >&2
    exit 1
fi

TARGET_HOST="$1"
TARGET_USER="$2"
TARGET_TRIPLE="$3"
SSH_TARGET="${TARGET_USER}@${TARGET_HOST}"

# Required when OOP_PLUGINS is non-empty. Path to the PKCS#8
# ed25519 private key matching a `*.pem` public key already
# installed under `/etc/evo/trust.d/` on every target. The
# script signs each staged bundle so the steward's discovery
# admits it at the trust class the manifest declares; an
# unsigned bundle is refused at admission with an explicit
# error from the framework, so the only way to reach the
# steady-state lifecycle property is to sign.
#
# Set this in the deploying operator's environment:
#   export EVO_PLUGIN_SIGNING_KEY=/path/to/key.pem
EVO_PLUGIN_SIGNING_KEY="${EVO_PLUGIN_SIGNING_KEY:-}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

# Sibling framework workspace clone hosts the `evo-plugin-tool`
# crate. The signing step shells into it via `--manifest-path`.
ENG_ROOT="$(cd "${REPO_ROOT}/../evo-core-eng" 2>/dev/null && pwd)" || {
    echo "WARN: sibling framework workspace clone not found at ${REPO_ROOT}/../evo-core-eng" >&2
    ENG_ROOT=""
}

# The distribution binary's canonical install path on the target.
TARGET_BIN_PATH="/opt/evo/bin/evo-device-audio"
TARGET_BIN_PREV="/opt/evo/bin/evo-device-audio.prev"

# The crate that produces the bundled steward binary. Same name
# as the binary it builds.
DIST_CRATE="evo-device-audio-distribution"
DIST_BIN="evo-device-audio"

# Out-of-process plugin bundles shipped alongside the steward
# binary. Each entry binds:
#   <plugin-name>:<plugin-crate>:<wire-binary>:<features>
# where <plugin-name> is the canonical name landing under
# `/opt/evo/plugins/<plugin-name>/` on the target,
# <plugin-crate> is the cargo `-p` package id,
# <wire-binary> is the binary cargo emits under
# `target/<triple>/release/`, and <features> is the optional
# `--features` arg the wire-binary cross-build receives
# (empty when no features apply).
#
# Each plugin's `manifest.oop.toml` is renamed to
# `manifest.toml` and the wire binary is renamed to
# `plugin.bin` (matching the manifest's `transport.exec`) when
# the bundle is staged for shipment.
#
# Plugins listed here are NO LONGER admitted via the
# distribution's Phase 1 compile-link path — Phase 2
# discovery picks them up from the search root the framework
# walks at boot, and the install / remove / update lifecycle
# reaches per-plugin without touching the steward binary.
# Shared OOP plugin list — MUST stay identical to build-bundle.sh.
# Sourced from one file so deploy and online-install cannot diverge.
# Format: <plugin-name>:<plugin-crate>:<wire-binary-name>:<features>
# shellcheck source=lib/oop-plugins.sh
source "${REPO_ROOT}/dist/scripts/lib/oop-plugins.sh"

# Every reference-distribution plugin now ships out-of-process.
# The framework's audio-routing, multi-room substrate, and
# audio-plane wire-proxies carry every per-plugin handle the
# plugin's `load()` requires across the subprocess boundary.
# Phase 1 compile-link admission is retired for the reference
# plugin set; vendor distributions retain the option of
# compile-link admission for plugins that benefit from in-
# process latency (none of the reference plugins do today).

# The installer's package step, run on the target. These are the
# installer's own functions, taken from evo-install.sh as they stand
# and shipped to the target as place_plugin_tool is, so the program
# to package map is the installer's and is never copied here.
PACKAGE_STEP_FUNCTIONS=(
    debian_package_for_binary
    extract_required_binaries
    extract_has_os_dependencies
    extract_required_system_services
    ensure_system_packages
)

# host_packages_step: every program and unit the shipped plugins
# declare is installed or enabled on the target, or the deploy stops
# naming what could not be. The plugins' privileges records are
# shipped to a scratch directory on the target (as the stage tree the
# installer reads), the installer's functions run there as root, and
# the scratch directory is removed.
host_packages_step() {
    local src fn remote stage name e
    src=""
    for fn in "${PACKAGE_STEP_FUNCTIONS[@]}"; do
        local body
        body="$(sed -n "/^${fn}() {\$/,/^}\$/p" "${SCRIPT_DIR}/evo-install.sh")"
        if [[ -z "${body}" ]]; then
            echo "FAIL: ${fn} not found in ${SCRIPT_DIR}/evo-install.sh" >&2
            return 3
        fi
        src+="${body}"$'\n'
    done
    stage="$(mktemp -d)"
    for e in "${OOP_PLUGINS[@]}"; do
        name="${e%%:*}"
        if [[ ! -f "${REPO_ROOT}/plugins/${name}/privileges.yaml" ]]; then
            echo "FAIL: ${name} privileges.yaml missing" >&2
            rm -rf "${stage}"
            return 3
        fi
        mkdir -p "${stage}/plugins/${name}"
        : > "${stage}/plugins/${name}/manifest.toml"
        cp "${REPO_ROOT}/plugins/${name}/privileges.yaml" \
            "${stage}/plugins/${name}/privileges.yaml"
    done
    remote="$(ssh "${SSH_TARGET}" 'mktemp -d')" || {
        echo "FAIL: could not make a scratch directory on the target" >&2
        rm -rf "${stage}"
        return 3
    }
    if ! tar -C "${stage}" -cf - . \
            | ssh "${SSH_TARGET}" "tar -C '${remote}' -xf -"; then
        echo "FAIL: could not ship the privileges records to the target" >&2
        rm -rf "${stage}"
        return 3
    fi
    rm -rf "${stage}"
    local rc=0 script
    script="$(printf '%s\nSTAGE_DIR=%q\nensure_system_packages\n' "${src}" "${remote}")"
    ssh "${SSH_TARGET}" 'sudo -n bash -s' <<<"${script}" || rc=$?
    ssh "${SSH_TARGET}" "rm -rf '${remote}'" || true
    if (( rc != 0 )); then
        echo "FAIL: the target's host packages are not in place (exit ${rc}); nothing else on the target has moved" >&2
        return 3
    fi
    return 0
}

echo "=== deploy-distribution.sh ==="
echo "Target:        ${SSH_TARGET}"
echo "Target triple: ${TARGET_TRIPLE}"
echo "Repo root:     ${REPO_ROOT}"
echo

# ----------------------------------------------------------
# [0/7] Pre-flight: target reachable + base install present
# + signing key resolvable when OOP plugins are shipped.
# ----------------------------------------------------------
echo "[0/7] pre-flight ..."

if [[ ${#OOP_PLUGINS[@]} -gt 0 ]]; then
    # Verify the commons-plugin trust root is on the target.
    # The framework's discovery refuses an unsigned-or-
    # signed-but-unauthorised bundle with an explicit error;
    # this check fails the deploy upfront with a clear
    # remediation hint instead of leaving the operator to read
    # the journal post-restart.
    if ! ssh -o BatchMode=yes -o ConnectTimeout=5 "${SSH_TARGET}" \
            "test -f /etc/evo/trust.d/commons-plugin-signing-public.pem \
                && test -f /etc/evo/trust.d/commons-plugin-signing-public.meta.toml" \
            >/dev/null 2>&1; then
        echo "FAIL: commons-plugin trust root missing on target" >&2
        echo "      Expected: /etc/evo/trust.d/commons-plugin-signing-public.{pem,meta.toml}" >&2
        echo "      Remediation: (re-)run bootstrap.sh on the target — Step 2.8" >&2
        echo "      installs the distribution-tier plugin trust root." >&2
        exit 1
    fi
fi

if [[ ${#OOP_PLUGINS[@]} -gt 0 ]]; then
    if [[ -z "${EVO_PLUGIN_SIGNING_KEY}" ]]; then
        echo "FAIL: OOP_PLUGINS is non-empty but EVO_PLUGIN_SIGNING_KEY is unset" >&2
        echo "      The steward refuses unsigned bundles at admission. Set:" >&2
        echo "        export EVO_PLUGIN_SIGNING_KEY=/path/to/private-key.pem" >&2
        echo "      The matching public key must already be installed under" >&2
        echo "      /etc/evo/trust.d/ on every target." >&2
        exit 1
    fi
    if [[ ! -r "${EVO_PLUGIN_SIGNING_KEY}" ]]; then
        echo "FAIL: EVO_PLUGIN_SIGNING_KEY=${EVO_PLUGIN_SIGNING_KEY} is not readable" >&2
        exit 1
    fi
    if [[ -z "${ENG_ROOT}" ]]; then
        echo "FAIL: cannot sign bundles — sibling framework workspace clone missing" >&2
        echo "      expected at ${REPO_ROOT}/../evo-core-eng" >&2
        exit 1
    fi
    echo "  ok (signing key: ${EVO_PLUGIN_SIGNING_KEY})"
    echo "  ok (framework tool source: ${ENG_ROOT})"
fi

# The track_detail smoke gate at step 7.5 imports websockets, which
# scripts/preflight/track-detail-smoke.py declares in its script
# header. Without it the gate dies at import after the target is
# already running the new bundle, and the deploy rolls the steward
# back. Refuse here, before anything on the target moves.
if ! python3 -c 'import sys, websockets; sys.exit(int(websockets.__version__.split(".")[0]) < 10)' >/dev/null 2>&1; then
    echo "FAIL: python3 on this dev box cannot import websockets>=10" >&2
    echo "      The track_detail smoke gate needs it (scripts/preflight/track-detail-smoke.py)." >&2
    echo "      Install it for this python3, or put a venv that has it first on PATH:" >&2
    echo "        python3 -m pip install 'websockets>=10'" >&2
    exit 1
fi
echo "  ok (python3 imports websockets for the smoke gate)"

if ! ssh -o BatchMode=yes -o ConnectTimeout=5 "${SSH_TARGET}" "
    set -e
    test -d /opt/evo/bin || {
        echo 'FAIL: /opt/evo/bin missing on target (run prototype-install.sh first)' >&2
        exit 1
    }
    test -f /etc/systemd/system/evo.service || {
        echo 'FAIL: evo.service unit missing on target (run prototype-install.sh first)' >&2
        exit 1
    }
    test -f /etc/systemd/system/evo.service.d/exec-start.conf || {
        echo 'WARN: exec-start.conf drop-in missing; systemd may launch the framework default binary on next restart (run bootstrap.sh)' >&2
    }
    test -f /etc/systemd/system/evo.service.d/hardware-audio-privileges.conf || {
        echo 'WARN: hardware-audio-privileges.conf drop-in missing; hardware.audio select_dac / clear_dac / modder writes will fail with Read-only file system inside the service namespace (run bootstrap.sh)' >&2
    }
" >/dev/null 2>&1; then
    echo "FAIL: target pre-flight failed; cannot continue" >&2
    exit 1
fi
echo "  ok"
echo

# ----------------------------------------------------------
# [0.5/7] Host packages. Before the build and before anything on
# the target moves: the installer's package step brings every
# program the shipped plugins declare (and the baseline), enables
# and verifies every declared unit, or stops this deploy naming
# what could not be installed.
# ----------------------------------------------------------
echo "[0.5/7] host packages (the installer's package step on the target) ..."
if ! host_packages_step; then
    exit 3
fi
echo "  ok"
echo

# ----------------------------------------------------------
# [1/7] Cross-build the steward binary + every OOP plugin's
# wire binary listed in OOP_PLUGINS. Each build is invoked
# independently so a failure in one bundle's wire binary
# leaves the others' artefacts intact for inspection.
# ----------------------------------------------------------
echo "[1/7] cross-build ${DIST_CRATE} + OOP wire binaries for ${TARGET_TRIPLE} ..."
cd "${REPO_ROOT}"

CROSS_HELPER="${REPO_ROOT}/scripts/cross-build.sh"

run_cross_build() {
    # Forward args directly to the cross helper or cargo
    # fallback. Returns the build command's exit code.
    if [[ -x "${CROSS_HELPER}" ]]; then
        "${CROSS_HELPER}" "${TARGET_TRIPLE}" --release "$@" >/dev/null 2>&1
    else
        cargo build --release --target "${TARGET_TRIPLE}" "$@" >/dev/null 2>&1
    fi
}

if ! run_cross_build --features alsa-substrate -p "${DIST_CRATE}"; then
    echo "FAIL: steward cross-build exited non-zero" >&2
    exit 2
fi

LOCAL_BIN="${REPO_ROOT}/target/${TARGET_TRIPLE}/release/${DIST_BIN}"
if [[ ! -x "${LOCAL_BIN}" ]]; then
    echo "FAIL: expected steward binary missing at ${LOCAL_BIN}" >&2
    exit 2
fi
echo "  ok (steward: ${LOCAL_BIN})"

for entry in "${OOP_PLUGINS[@]}"; do
    IFS=':' read -r p_name p_crate p_wire p_features <<< "${entry}"
    if [[ -n "${p_features}" ]]; then
        if ! run_cross_build -p "${p_crate}" --bin "${p_wire}" --features "${p_features}"; then
            echo "FAIL: ${p_name} wire-binary cross-build exited non-zero" >&2
            exit 2
        fi
    else
        if ! run_cross_build -p "${p_crate}" --bin "${p_wire}"; then
            echo "FAIL: ${p_name} wire-binary cross-build exited non-zero" >&2
            exit 2
        fi
    fi
    p_local_bin="${REPO_ROOT}/target/${TARGET_TRIPLE}/release/${p_wire}"
    if [[ ! -x "${p_local_bin}" ]]; then
        echo "FAIL: expected wire binary missing at ${p_local_bin}" >&2
        exit 2
    fi
    echo "  ok (plugin ${p_name}: ${p_local_bin})"
done
echo

# ----------------------------------------------------------
# [2/7] Stop the steward; preserve previous binary.
# ----------------------------------------------------------
echo "[2/7] stop steward + preserve previous binary as evo-device-audio.prev ..."
# Client-side expansion of ${TARGET_BIN_PATH} / ${TARGET_BIN_PREV} is intentional:
# both are resolved from this dev-box script's env and passed as literals to the
# target's shell so the operator sees the actual paths in the executed command.
# shellcheck disable=SC2029
if ! ssh "${SSH_TARGET}" "
    set -e
    sudo -n systemctl stop evo || true
    if [ -f ${TARGET_BIN_PATH} ]; then
        sudo -n cp ${TARGET_BIN_PATH} ${TARGET_BIN_PREV}
    fi
"; then
    echo "FAIL: could not stop steward on target" >&2
    exit 3
fi
echo "  ok"
echo

# ----------------------------------------------------------
# [3/7] scp the new steward binary + every OOP plugin bundle
# + install in place. Each plugin bundle is staged locally as
# a directory containing `manifest.toml` (renamed from the
# `manifest.oop.toml` template) and `plugin.bin` (the wire
# binary renamed per the manifest's `transport.exec`), then
# scp'd to a temp location and atomically promoted to
# `/opt/evo/plugins/<plugin-name>/`. The steward's Phase 2
# discovery walks `/opt/evo/plugins/` at boot and admits each
# bundle.
# ----------------------------------------------------------
echo "[3/7] scp + install steward binary + OOP plugin bundles ..."

# Sweep stale OOP bundle dirs on the target. Plugin dirs
# under `/opt/evo/plugins/` that are NOT in this deploy's
# `OOP_PLUGINS` array are stale — either from an earlier
# deploy that has since reverted a plugin to Phase 1
# compile-link admission, or from a plugin name that's been
# retired entirely. Leaving them in place causes the
# framework's Phase 2 discovery to attempt admission, fail
# (because the matching Phase 1 path admits the same plugin
# first, or because the bundle no longer matches the live
# plugin contract), and emit noisy `skipping plugin: admission
# failed` log lines on every boot.
EXPECTED_DIRS=""
for entry in "${OOP_PLUGINS[@]}"; do
    IFS=':' read -r p_name _ _ _ <<< "${entry}"
    EXPECTED_DIRS="${EXPECTED_DIRS} ${p_name}"
done
# Client-side expansion of ${EXPECTED_DIRS} is intentional: the deploy script
# assembles the expected plugin-directory list on the dev box and passes it as a
# literal to the target's `case` construct. Escaped `\$d` / `\$name` remain for
# the remote shell.
# shellcheck disable=SC2029
if ! ssh "${SSH_TARGET}" "
    set -e
    if [ -d /opt/evo/plugins ]; then
        for d in /opt/evo/plugins/*/; do
            name=\$(basename \"\$d\")
            case \" ${EXPECTED_DIRS} \" in
                *\" \$name \"*) ;;
                *) sudo -n rm -rf \"\$d\" && echo \"  swept stale: \$name\" ;;
            esac
        done
    fi
"; then
    echo "FAIL: stale bundle sweep on target failed" >&2
    exit 3
fi

TMP_REMOTE="/tmp/evo-device-audio.deploy.$$"
if ! scp -q "${LOCAL_BIN}" "${SSH_TARGET}:${TMP_REMOTE}"; then
    echo "FAIL: scp steward binary to target failed" >&2
    exit 3
fi
# Client-side expansion of ${TMP_REMOTE} / ${TARGET_BIN_PATH} is intentional:
# the deploy script owns both paths and passes them as literals for the target's
# install(1) invocation.
# shellcheck disable=SC2029
if ! ssh "${SSH_TARGET}" "
    set -e
    sudo -n install -m 0755 -o root -g root ${TMP_REMOTE} ${TARGET_BIN_PATH}
    rm -f ${TMP_REMOTE}
"; then
    echo "FAIL: install steward binary on target failed" >&2
    exit 3
fi
echo "  ok (steward installed)"

# evo-plugin-tool beside the steward. The installer's own
# place_plugin_tool is shipped to the target and run there as
# root, so a deploy fetches and verifies the tool exactly as an
# install does: the pinned 0.1.13.0 slot, its sha256, then its
# signature against the target's commons plugin key.
PLACE_PLUGIN_TOOL="$(sed -n '/^place_plugin_tool() {$/,/^}$/p' "${SCRIPT_DIR}/evo-install.sh")"
if [[ -z "${PLACE_PLUGIN_TOOL}" ]]; then
    echo "FAIL: place_plugin_tool not found in ${SCRIPT_DIR}/evo-install.sh" >&2
    exit 3
fi
if ! printf '%s\nplace_plugin_tool\n' "${PLACE_PLUGIN_TOOL}" \
        | ssh "${SSH_TARGET}" 'sudo -n bash -s'; then
    echo "FAIL: place evo-plugin-tool on target failed" >&2
    exit 3
fi
echo "  ok (evo-plugin-tool installed)"

for entry in "${OOP_PLUGINS[@]}"; do
    IFS=':' read -r p_name p_crate p_wire _ <<< "${entry}"
    p_local_bin="${REPO_ROOT}/target/${TARGET_TRIPLE}/release/${p_wire}"
    p_manifest_src="${REPO_ROOT}/plugins/${p_name}/manifest.oop.toml"
    if [[ ! -f "${p_manifest_src}" ]]; then
        echo "FAIL: ${p_name} manifest.oop.toml missing at ${p_manifest_src}" >&2
        exit 3
    fi

    # Stage the bundle locally so the layout matches what the
    # framework's Phase 2 walks: <plugin-name>/{manifest.toml,
    # plugin.bin, privileges.yaml}. The staging dir is per-target-triple so
    # parallel deploys to different architectures don't trample
    # each other.
    p_stage_dir="${REPO_ROOT}/target/${TARGET_TRIPLE}/release/bundles/${p_name}"
    rm -rf "${p_stage_dir}"
    mkdir -p "${p_stage_dir}"
    cp "${p_manifest_src}" "${p_stage_dir}/manifest.toml"
    cp "${p_local_bin}" "${p_stage_dir}/plugin.bin"
    chmod 0755 "${p_stage_dir}/plugin.bin"

    # Ship the plugin's privileges contract. Every functional
    # plugin bundle MUST carry privileges.yaml — the steward's
    # compulsory admission-time OS-dependency parity gate reads
    # it before spawn. Not part of the signing message (only
    # manifest.toml + plugin.bin sign), so this is a simple copy.
    p_privileges_src="${REPO_ROOT}/plugins/${p_name}/privileges.yaml"
    if [[ ! -f "${p_privileges_src}" ]]; then
        echo "FAIL: ${p_name} privileges.yaml missing at ${p_privileges_src}" >&2
        exit 3
    fi
    cp "${p_privileges_src}" "${p_stage_dir}/privileges.yaml"

    # Sign the bundle. The framework's discovery refuses
    # unsigned bundles at admission with an explicit error;
    # signing is the only path to the trust class the
    # manifest declares. `evo-plugin-tool sign` writes
    # `manifest.sig` next to `manifest.toml`.
    if ! cargo run --quiet --release \
            --manifest-path "${ENG_ROOT}/Cargo.toml" \
            -p evo-plugin-tool -- \
            sign "${p_stage_dir}" --key "${EVO_PLUGIN_SIGNING_KEY}" \
            >/dev/null 2>&1; then
        echo "FAIL: signing ${p_name} bundle failed" >&2
        echo "      ran: cargo run --manifest-path ${ENG_ROOT}/Cargo.toml -p evo-plugin-tool -- sign ${p_stage_dir} --key ${EVO_PLUGIN_SIGNING_KEY}" >&2
        exit 3
    fi
    if [[ ! -f "${p_stage_dir}/manifest.sig" ]]; then
        echo "FAIL: ${p_stage_dir}/manifest.sig missing after sign" >&2
        exit 3
    fi

    p_remote_tmp="/tmp/evo-plugin-${p_name}.deploy.$$"
    if ! scp -qr "${p_stage_dir}" "${SSH_TARGET}:${p_remote_tmp}"; then
        echo "FAIL: scp ${p_name} bundle to target failed" >&2
        exit 3
    fi
    # Client-side expansion of ${p_name} / ${p_remote_tmp} is intentional: the
    # deploy loop owns both values and passes them as literals so the target
    # shell installs each bundle under its own /opt/evo/plugins/<p_name>/ dir.
    # shellcheck disable=SC2029
    if ! ssh "${SSH_TARGET}" "
        set -e
        sudo -n mkdir -p /opt/evo/plugins/${p_name}
        sudo -n install -m 0644 -o root -g root \
            ${p_remote_tmp}/manifest.toml \
            /opt/evo/plugins/${p_name}/manifest.toml
        sudo -n install -m 0644 -o root -g root \
            ${p_remote_tmp}/manifest.sig \
            /opt/evo/plugins/${p_name}/manifest.sig
        sudo -n install -m 0755 -o root -g root \
            ${p_remote_tmp}/plugin.bin \
            /opt/evo/plugins/${p_name}/plugin.bin
        sudo -n install -m 0644 -o root -g root \
            ${p_remote_tmp}/privileges.yaml \
            /opt/evo/plugins/${p_name}/privileges.yaml
        rm -rf ${p_remote_tmp}
    "; then
        echo "FAIL: install ${p_name} bundle on target failed" >&2
        exit 3
    fi
    echo "  ok (plugin ${p_name} installed)"
done
echo

# ----------------------------------------------------------
# Cache purge for the metadata.online plugin's entity_bio
# cache. The bio cache-key format was namespaced from
# `<name>` to `<mbid|name>/<...>` to prevent same-name
# collisions (Passenger the musician vs the transport common
# noun, and the whole class of artists whose names collide
# with English words). Old-format `<name>`-keyed entries
# under state/bio_cache/ can be orphaned poisoned entries
# from before the fix — they are no longer read by the new
# code, but a pruning pass on deploy makes the migration
# explicit and prevents disk bloat.
#
# Applied ONLY to org.evoframework.metadata.online. Other
# plugins' state dirs are untouched.
# ----------------------------------------------------------
if ssh "${SSH_TARGET}" \
        "test -d /var/lib/evo/plugins/org.evoframework.metadata.online/state/bio_cache" \
        >/dev/null 2>&1; then
    echo "cache purge: metadata.online bio_cache — orphan old-format entries ..."
    if ! ssh "${SSH_TARGET}" "
        set -e
        sudo -n rm -rf /var/lib/evo/plugins/org.evoframework.metadata.online/state/bio_cache/*
    "; then
        echo "WARN: bio_cache purge failed on target — the plugin will still function; \
              old-format entries will simply never be read. Refusing to fail the deploy \
              on cache hygiene." >&2
    else
        echo "  ok"
    fi
fi
echo

# ----------------------------------------------------------
# [4/7] Install catalogue. Composes the same way bootstrap.sh
# does (prepend `schema_version = 1` to dist/catalogue/
# audio-rack.toml) and atomically installs at the canonical
# /opt/evo/catalogue/default.toml path. Catalogue updates MUST
# travel with binary updates — a steward that declares a new
# subject type in code but does not see it in the catalogue
# refuses the announce at admission (catalogue/binary version
# skew is a textbook operational landmine). Running this on
# every deploy makes the steward + catalogue coherent by
# construction; if dist/catalogue/audio-rack.toml hasn't
# changed the install is a byte-identical no-op.
#
# Backup posture mirrors bootstrap.sh: when the new composed
# file differs from the prior install, the prior is preserved
# as default.toml.prev for single-step rollback.
# ----------------------------------------------------------
echo "[4/7] install catalogue (composed from dist/catalogue/audio-rack.toml) ..."
CATALOGUE_LOCAL_FRAGMENT="${REPO_ROOT}/dist/catalogue/audio-rack.toml"
if [[ ! -f "${CATALOGUE_LOCAL_FRAGMENT}" ]]; then
    echo "FAIL: catalogue fragment missing at ${CATALOGUE_LOCAL_FRAGMENT}" >&2
    exit 3
fi
CATALOGUE_COMPOSED="$(mktemp)"
{
    echo "# Composed by dist/scripts/deploy-distribution.sh"
    echo "# Source fragment: ${CATALOGUE_LOCAL_FRAGMENT}"
    echo
    echo "schema_version = 1"
    echo
    cat "${CATALOGUE_LOCAL_FRAGMENT}"
} > "${CATALOGUE_COMPOSED}"
CATALOGUE_REMOTE_TMP="/tmp/evo-catalogue-$$.toml"
if ! scp -q "${CATALOGUE_COMPOSED}" \
    "${SSH_TARGET}:${CATALOGUE_REMOTE_TMP}"; then
    rm -f "${CATALOGUE_COMPOSED}"
    echo "FAIL: scp catalogue to target failed" >&2
    exit 3
fi
rm -f "${CATALOGUE_COMPOSED}"
# Client-side expansion of ${CATALOGUE_REMOTE_TMP} is intentional: this script
# owns the tmp path and passes it as a literal so the target's cmp / install
# operate against a fixed known name.
# shellcheck disable=SC2029
if ! ssh "${SSH_TARGET}" "
    set -e
    sudo -n install -d -m 0755 -o root -g root /opt/evo/catalogue
    if [[ -f /opt/evo/catalogue/default.toml ]] && \
       ! cmp -s ${CATALOGUE_REMOTE_TMP} /opt/evo/catalogue/default.toml; then
        sudo -n cp -a /opt/evo/catalogue/default.toml \
            /opt/evo/catalogue/default.toml.prev
    fi
    sudo -n install -m 0644 -o root -g root \
        ${CATALOGUE_REMOTE_TMP} /opt/evo/catalogue/default.toml
    rm -f ${CATALOGUE_REMOTE_TMP}
"; then
    echo "FAIL: install catalogue on target failed" >&2
    exit 3
fi
echo "  ok"
echo

# ----------------------------------------------------------
# [5/7] Install asound.conf. Composes the same way bootstrap.sh
# does (sed-substitute @EVO_AUDIO_CARD@ in dist/alsa/asound.conf)
# and atomically installs at /etc/asound.conf. The substituted
# card name is extracted from the target's CURRENT
# /etc/asound.conf so the operator's first-install card choice
# is preserved verbatim across redeploys.
#
# asound.conf changes MUST travel with binary changes that
# depend on them — when the playback chain's ALSA composition
# shape changes (e.g. MPD-level vs ALSA-tee tap split), the
# steward's plugins probe the new asound at admission. A binary
# that expects a new pcm definition but reads a stale
# asound.conf yields a half-state at the audio layer. Running
# this on every deploy makes the steward + asound.conf coherent
# by construction; if dist/alsa/asound.conf (composed) hasn't
# changed the install is a byte-identical no-op.
#
# Refuses with a clear error if the target has no
# /etc/asound.conf to extract the card name from — that
# indicates bootstrap.sh has not yet run on the target and the
# operator must run it first (it owns the snd-aloop module
# load + the systemd drop-ins that deploy alone cannot
# stand up).
#
# Backup posture mirrors the catalogue step: when the new
# composed file differs from the prior install, the prior is
# preserved as /etc/asound.conf.prev for single-step rollback.
# ----------------------------------------------------------
echo "[5/7] install asound.conf (composed from dist/alsa/asound.conf) ..."
ASOUND_LOCAL_TEMPLATE="${REPO_ROOT}/dist/alsa/asound.conf"
if [[ ! -f "${ASOUND_LOCAL_TEMPLATE}" ]]; then
    echo "FAIL: asound.conf template missing at ${ASOUND_LOCAL_TEMPLATE}" >&2
    exit 3
fi
# Extract the substituted card name from the target's CURRENT
# /etc/asound.conf. Both `pcm.evo_dac` and `ctl.evo` use the
# same card name; either yields the value. awk extracts the
# ctl.evo block; sed pulls the quoted card name out.
CARD_NAME="$(ssh "${SSH_TARGET}" '
    awk "/^ctl\\.evo \\{/,/^\\}/" /etc/asound.conf 2>/dev/null \
        | sed -n "s/.*card *\"\\([^\"]*\\)\".*/\\1/p" | head -1
')"
if [[ -z "${CARD_NAME}" ]]; then
    echo "FAIL: could not extract @EVO_AUDIO_CARD@ value from target's" >&2
    echo "      /etc/asound.conf (bootstrap.sh must have run first)" >&2
    exit 3
fi
ASOUND_COMPOSED="$(mktemp)"
sed -e "s|@EVO_AUDIO_CARD@|${CARD_NAME}|g" \
    "${ASOUND_LOCAL_TEMPLATE}" > "${ASOUND_COMPOSED}"
# Placeholder-residue invariant: refuse to install a file that
# still carries any `@SOMETHING@` token (substitution chain
# incomplete; a silent install leaves audio unplayable).
if RESIDUE="$(grep -oE '@[A-Z_][A-Z0-9_]*@' "${ASOUND_COMPOSED}" \
        | sort -u | head -5)"; [[ -n "${RESIDUE}" ]]; then
    echo "FAIL: rendered asound.conf still carries unresolved placeholders:" >&2
    printf '%s\n' "${RESIDUE}" | sed 's/^/  /' >&2
    rm -f "${ASOUND_COMPOSED}"
    exit 3
fi
ASOUND_REMOTE_TMP="/tmp/evo-asound-$$.conf"
if ! scp -q "${ASOUND_COMPOSED}" \
    "${SSH_TARGET}:${ASOUND_REMOTE_TMP}"; then
    rm -f "${ASOUND_COMPOSED}"
    echo "FAIL: scp asound.conf to target failed" >&2
    exit 3
fi
rm -f "${ASOUND_COMPOSED}"
# Client-side expansion of ${ASOUND_REMOTE_TMP} is intentional: this script
# owns the tmp path and passes it as a literal so the target's cmp / install
# operate against a fixed known name.
# shellcheck disable=SC2029
if ! ssh "${SSH_TARGET}" "
    set -e
    if [[ -f /etc/asound.conf ]] && \
       ! cmp -s ${ASOUND_REMOTE_TMP} /etc/asound.conf; then
        sudo -n cp -a /etc/asound.conf /etc/asound.conf.prev
    fi
    sudo -n install -m 0644 -o root -g root \
        ${ASOUND_REMOTE_TMP} /etc/asound.conf
    rm -f ${ASOUND_REMOTE_TMP}
"; then
    echo "FAIL: install asound.conf on target failed" >&2
    exit 3
fi
echo "  ok (card=${CARD_NAME})"
echo

# ----------------------------------------------------------
# [6/7] The packages and units the plugins declare were brought at
# step 0.5 by the installer's own package step, which also enabled
# and verified every declared required_system_services unit. There
# is no second, units-only path here: a unit enabled without the
# package that provides it is how a plugin was refused at admission
# on a box that happened to lack the package.
# ----------------------------------------------------------
echo "[6/7] start steward ..."
# The admission verdict at step 7 reads the journal from here on,
# so a refusal from an earlier start cannot count against this one.
STEWARD_STARTED_AT="$(ssh "${SSH_TARGET}" 'date "+%Y-%m-%d %H:%M:%S"')"
if ! ssh "${SSH_TARGET}" 'sudo -n systemctl start evo'; then
    echo "FAIL: systemctl start evo returned non-zero" >&2
    exit 4
fi
# Brief settle window before the verify probe.
sleep 3
# Companion units (evo-ui, evo-kiosk) inherit `Requires=evo`
# via the depends-on-evo drop-in, so systemd stops them
# automatically when this deploy stopped evo above. On evo
# restart, systemd does NOT auto-start them (no reverse
# `Wants=` from evo). Restart them explicitly here so the
# operator surface returns to service in the same deploy
# cycle. Each is best-effort: a target without the unit
# installed (evo-ui was optional in earlier builds) skips
# cleanly; `restart` semantics start-if-inactive.
if ssh "${SSH_TARGET}" 'systemctl cat evo-ui.service >/dev/null 2>&1'; then
    ssh "${SSH_TARGET}" 'sudo -n systemctl restart evo-ui.service' \
        || echo "WARN: evo-ui.service restart returned non-zero (operator UI may be down until manual restart)" >&2
fi
if ssh "${SSH_TARGET}" 'systemctl cat evo-kiosk.service >/dev/null 2>&1'; then
    ssh "${SSH_TARGET}" 'sudo -n systemctl restart evo-kiosk.service' \
        || echo "WARN: evo-kiosk.service restart returned non-zero (kiosk display may be blank until manual restart)" >&2
fi
echo "  ok"
echo

# ----------------------------------------------------------
# [7/7] Verify service is active + steward emitted ready.
# ----------------------------------------------------------
echo "[7/7] verify ..."
ACTIVE_STATE="$(ssh "${SSH_TARGET}" 'systemctl is-active evo' 2>/dev/null || true)"
if [[ "${ACTIVE_STATE}" != "active" ]]; then
    echo "FAIL: evo.service is not active (state=${ACTIVE_STATE})" >&2
    echo "      check 'journalctl -u evo --no-pager -n 80' on the target" >&2
    exit 4
fi
echo "  [ok]  evo.service active"

# `grep -c` returns 1 when it counts zero matches. Under
# `set -euo pipefail`, that exit status propagates out of the
# ssh command and out of the command substitution, and Bash 5
# treats the failure as a `set -e` trigger even for
# assignment-form command substitutions. `|| true` on the
# remote side coerces "no matches" to a clean exit 0; grep -c
# has already printed its zero count to stdout before exiting,
# so PLUGIN_HITS captures the count either way. `|| echo 0`
# would double-print (grep prints 0, then echo prints 0),
# yielding "0\n0" and breaking the numeric comparison below.
READY_HITS="$(ssh "${SSH_TARGET}" \
    'sudo -n journalctl -u evo --since "30 seconds ago" --no-pager 2>&1 \
        | grep -cE "evo [a-z0-9-]+ listener ready|runtime: ready|OOP (plugin|warden\+respondent) server bound|evo ready|server listening|fast path listening" \
        || true')"
if [[ "${READY_HITS}" -ge 1 ]]; then
    echo "  [ok]  steward emitted ready / listening signals (${READY_HITS} matching lines)"
else
    echo "  [WARN] no ready / listening signal in the last 30 s of evo journal"
    echo "         (check 'journalctl -u evo --no-pager -n 80' on the target)"
fi

# Verify every OOP plugin this deploy shipped admitted on this
# start. A plugin the framework refused (`skipping plugin <name>:
# admission failed`), or one with no socket under
# /run/evo/plugins/ once admission has settled, fails the deploy.
# The decision is in lib/ so the regression suite can drive it
# without a box.
SHIPPED_PLUGINS=()
for entry in "${OOP_PLUGINS[@]}"; do
    IFS=':' read -r p_name _ _ <<< "${entry}"
    SHIPPED_PLUGINS+=("${p_name}")
done
# Wait up to 60 s for every socket; a refused plugin never binds
# one, so the wait ends at the deadline and the verdict names it.
# Client-side expansion of ${#SHIPPED_PLUGINS[@]} is intentional: the
# deploy owns the count and inlines it; escaped `\$` stays remote.
# shellcheck disable=SC2029
ADMITTED_PLUGINS="$(ssh "${SSH_TARGET}" "
    deadline=\$(( \$(date +%s) + 60 ))
    while [ \"\$(find /run/evo/plugins -maxdepth 1 -name '*.sock' 2>/dev/null | wc -l)\" -lt ${#SHIPPED_PLUGINS[@]} ] \
        && [ \"\$(date +%s)\" -lt \"\${deadline}\" ]; do
        sleep 1
    done
    find /run/evo/plugins -maxdepth 1 -name '*.sock' -printf '%f\n' 2>/dev/null | sed 's/\.sock\$//'
" || true)"
# shellcheck disable=SC2029
STEWARD_JOURNAL="$(ssh "${SSH_TARGET}" \
    "sudo -n journalctl -u evo --since '${STEWARD_STARTED_AT}' --no-pager -o cat 2>&1" || true)"
# shellcheck source=lib/plugin-admission-verdict.sh
source "${REPO_ROOT}/dist/scripts/lib/plugin-admission-verdict.sh"
if ! plugin_admission_verdict "${STEWARD_JOURNAL}" "${ADMITTED_PLUGINS}" "${SHIPPED_PLUGINS[@]}"; then
    echo "FAIL: a shipped plugin was refused at admission or never admitted" >&2
    echo "      check 'journalctl -u evo -b --no-pager | grep \"skipping plugin\"' on the target" >&2
    exit 4
fi

# ----------------------------------------------------------
# Deploy gate: track_detail full-source smoke. Refuses to
# declare the deploy complete unless every gated source on
# the composite track_detail endpoint returns non-error.
# Catches the exact regression class UI has already paid for
# (half-landed wire codec drops payload_b64; metadata plugins
# return status=error; every dependent source falls silent).
# On FAIL: automatically restore `.prev` on this rig +
# exit 5. No half-landed protocol work reaches a listening
# device.
# ----------------------------------------------------------
echo
echo "[7.5/7] track_detail full-source smoke (deploy gate) ..."
SMOKE_SCRIPT="${REPO_ROOT}/scripts/preflight/track-detail-smoke.py"
if [[ ! -x "${SMOKE_SCRIPT}" ]]; then
    echo "FAIL: track_detail smoke script missing / not executable at ${SMOKE_SCRIPT}" >&2
    exit 5
fi
if ! python3 "${SMOKE_SCRIPT}" "${TARGET_HOST}" "${TARGET_USER}"; then
    echo
    echo "FAIL: track_detail smoke refused the deploy — restoring \`.prev\` on ${TARGET_HOST}" >&2
    # Client-side expansion of ${TARGET_BIN_PREV} / ${TARGET_BIN_PATH} is
    # intentional: the deploy script owns both paths and inlines them so the
    # rollback executes against the exact same paths used at install time.
    # shellcheck disable=SC2029
    ssh "${SSH_TARGET}" "
        set -e
        sudo -n systemctl stop evo
        sudo -n cp ${TARGET_BIN_PREV} ${TARGET_BIN_PATH}
        sudo -n systemctl start evo
    " || echo "WARN: rollback to .prev on ${TARGET_HOST} also failed — operator intervention required" >&2
    # Same companion-unit restart as the happy path — rollback
    # ALSO takes evo down, so evo-ui and evo-kiosk need to be
    # brought back with the restored steward or the operator
    # sees a blank UI after a failed deploy on top of the
    # smoke-refuse itself.
    if ssh "${SSH_TARGET}" 'systemctl cat evo-ui.service >/dev/null 2>&1'; then
        ssh "${SSH_TARGET}" 'sudo -n systemctl restart evo-ui.service' \
            || echo "WARN: evo-ui.service restart on rollback also failed" >&2
    fi
    if ssh "${SSH_TARGET}" 'systemctl cat evo-kiosk.service >/dev/null 2>&1'; then
        ssh "${SSH_TARGET}" 'sudo -n systemctl restart evo-kiosk.service' \
            || echo "WARN: evo-kiosk.service restart on rollback also failed" >&2
    fi
    exit 5
fi
echo

echo "=== deploy-distribution.sh complete ==="
echo "Steward binary deployed to ${SSH_TARGET}:${TARGET_BIN_PATH}"
echo "Previous steward binary preserved at ${SSH_TARGET}:${TARGET_BIN_PREV}"
for entry in "${OOP_PLUGINS[@]}"; do
    IFS=':' read -r p_name _ _ <<< "${entry}"
    echo "OOP plugin bundle deployed to ${SSH_TARGET}:/opt/evo/plugins/${p_name}/"
done
echo "Rollback: ssh ${SSH_TARGET} 'sudo -n cp ${TARGET_BIN_PREV} ${TARGET_BIN_PATH} && sudo -n systemctl restart evo'"
