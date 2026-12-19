#!/usr/bin/env bash
# evo-install.sh — operator-facing online installer + reset
# primitives for evo-device-audio.
#
# The installer is the operator-visible entry point. It
# fetches a signed artefact bundle from the project's artefact
# channel, verifies the signature against a trust root pinned
# in this script, applies the bundle to the device as a
# single deterministic walk, and reports a structured
# post-condition. The operator runs ONE command; the existing
# bootstrap + deploy + reset walkers in `dist/scripts/`
# collapse into this surface for operator-facing flows.
#
# Five primitives, one per --mode value:
#
#   --mode=install
#       (default) Fresh device first install. Stages the
#       bundle, places /opt/evo, /etc/evo, sudoers, systemd
#       unit + drop-ins, ALSA + MPD reference configs,
#       creates the music library skeleton, starts the
#       steward, verifies the post-condition.
#
#   --mode=reinstall
#       Full wipe + reinstall. NOTHING survives the wipe —
#       /opt/evo, /etc/evo, sudoers entries, systemd unit
#       + drop-ins, /var/lib/evo (including the music
#       library), ALSA + MPD evo additions are all
#       removed. The host returns to its pre-evo state, then
#       the install flow runs. Post-condition identical to
#       --mode=install. Use when the operator wants a
#       guaranteed clean reset.
#
#   --mode=reinstall --keep-music
#       Vanilla Debian, upgrade, install, and the music library
#       put back, in the one command. Steps, in order:
#         1. fetch and verify the bundle; apt-get update and
#            upgrade; fetch the packaged copy of every modified
#            configuration file of every installed package except
#            sudo, openssh-server, ifupdown and dhcpcd-base, and
#            except the boot loader files, /boot and the hostname.
#            Nothing is removed or moved yet, so an unreachable
#            network leaves the host as it was.
#         2. stop the steward, unmount everything under
#            /var/lib/evo, hash /var/lib/evo/music (the local
#            filesystem), and move that tree aside by rename.
#         3. remove /opt/evo, /etc/evo, the evo sudoers, units
#            and drop-ins, the evo ALSA and MPD additions,
#            /var/lib/evo and the updater's settings and state
#            (/etc/evo-updater, /var/lib/evo-updater); put the
#            packaged configuration back.
#         4. run the install flow of --mode=install, including
#            the boot piece.
#         5. put the music library back and fail the run (exit
#            5) unless its hash is byte-equal to step 2's.
#       Settings, credentials, pairing, household, queue and
#       play history are not put back. A run that stops after
#       step 2 leaves the library under /var/lib/evo-music-aside;
#       the same command, run again, puts it back first.
#
#   --mode=wipe-config
#       Wipe binaries + config + runtime state. PRESERVE the
#       music library. Re-fetches the bundle and re-applies
#       /opt/evo + /etc/evo + sudoers + drop-ins. Operator
#       config, admitted peers, groups, audio.options, and
#       every credential go back to installer-shipped
#       defaults. The music library content-hash list is
#       byte-equal before and after the operation.
#
#   --mode=wipe-user-data
#       Vacuum operator-generated state. PRESERVE binaries,
#       configs, sudoers, systemd, trust roots, asound,
#       mpd, AND the music library. The steward regenerates
#       its canonical_id, chain genesis, bootstrap token,
#       and signing keys on next start. Use when the
#       operator wants the device to behave as if first-
#       booting without re-installing.
#
#   --mode=upgrade
#       In-place upgrade of an installed player. Refuses when Evo
#       is not installed. Steps, in order:
#         1. hash /var/lib/evo/music (the local filesystem).
#         2. fetch and verify the bundle and show it complete. A
#            bundle that fails any of this changes nothing.
#         3. apt-get update and apt-get upgrade, keeping the
#            operator's configuration files; add the packages the
#            bundle's plugins need.
#         4. stop the steward, replace /opt/evo (steward, plugins,
#            catalogue, UI) and the evo units, and run the
#            placement of the install flow, boot and kiosk
#            included.
#         5. start, verify, and fail the run (exit 5) unless the
#            music hash is byte-equal to step 1's.
#       Settings, credentials, pairing, household, queue and play
#       history stay: /var/lib/evo and /etc/evo are not removed,
#       and the music library is not moved. This mode never runs
#       the full wipe, never puts packaged configuration files
#       back, and never sets the library aside. --keep-music is
#       refused. The placement writes the distribution's default
#       plugin configuration files under /etc/evo/plugins.d (the
#       network, artwork.online and multi-room files) only when they
#       are absent; a file that is there is kept.
#
# Channel selection:
#
#   EVO_BUNDLE_URL_BASE selects the artefact source. The
#   default is the artefacts GitHub Release Latest asset
#   (the first-boot tarball is not a git blob).
#   Override the value to point at a developer-side HTTP
#   server hosting an unreleased bundle during release-cut
#   preparation.
#
# Usage:
#
#   curl -fsSL <URL>/install | sudo bash                       # default install
#   curl -fsSL <URL>/install -o evo-install.sh
#   sudo bash evo-install.sh --mode=install
#   sudo bash evo-install.sh --mode=reinstall
#   sudo bash evo-install.sh --mode=reinstall --keep-music
#   sudo bash evo-install.sh --mode=upgrade
#   sudo bash evo-install.sh --mode=wipe-config
#   sudo bash evo-install.sh --mode=wipe-user-data
#   sudo bash evo-install.sh --piece evo-ui-shell --version 0.1.13
#
# Flags:
#   --keep-music   With --mode=reinstall only: keep the music
#                  library (see above). Refused with any other mode.
#
# Env tunables (apply across modes):
#   EVO_BUNDLE_URL_BASE         Channel-base URL.
#   EVO_BUNDLE_VERSION          Pin a specific bundle version.
#   EVO_BUNDLE_TRUST_ROOT_PEM   Override the pinned trust root
#                               (vendor-signed bundle).
#   EVO_SERVICE_USER            Service user (default: SUDO_USER
#                               or lowest non-system uid).
#   EVO_INSTALL_MUSIC_LIBRARY=0 Skip music-library skeleton at
#                               install time. Default: create.
#   EVO_ACCEPTANCE_SIGNING_KEY  Optional path to ed25519 PEM
#                               used to sign the emitted
#                               evidence record. Unsigned
#                               (placeholder) when absent.
#   EVO_INSTALL_EVIDENCE_OUT    Path to write the primitive's
#                               evidence record. Default:
#                               /var/lib/evo/evidence/
#                               <primitive>-<arch>.toml
#                               (created if absent).
#
# Exit codes:
#   0 — primitive succeeded; post-condition verified.
#   1 — operator error (wrong invocation, missing prerequisite,
#       no sudo).
#   2 — fetch error (bundle URL unreachable, signature file
#       missing).
#   3 — signature verification failed.
#   4 — apply error (a stage on the target failed).
#   5 — post-condition verification failed (service did not
#       become active, plugin failed to admit, music-library
#       hash diverged on a preserve-music primitive, etc.).

set -euo pipefail

# -------- Pinned trust root --------
#
# Public component of the ed25519 key the bundle was signed
# with. The bundle's signature must verify against this
# value or the install refuses. Operators who want to
# install a vendor-signed bundle override
# EVO_BUNDLE_TRUST_ROOT_PEM with their own pinned key.
EVO_BUNDLE_TRUST_ROOT_PEM_DEFAULT="-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEAvJqIhluihUhLY435rJZnIjskDS9affTKSDUIYVIjVE0=
-----END PUBLIC KEY-----"
EVO_BUNDLE_TRUST_ROOT_PEM="${EVO_BUNDLE_TRUST_ROOT_PEM:-${EVO_BUNDLE_TRUST_ROOT_PEM_DEFAULT}}"

# -------- Defaults --------
# Default URL is the artefacts GitHub Release of the cut this script
# belongs to, not the Latest pointer. The first-boot tarball is
# ~110 MB; it is not a git blob (GitHub rejects files over 100 MB).
# Pin another cut with EVO_BUNDLE_URL_BASE=.../releases/download/<tag>.
# Override to point at a developer-side HTTP server during
# release-cut preparation.
EVO_BUNDLE_URL_BASE="${EVO_BUNDLE_URL_BASE:-https://github.com/foonerd/evo-device-audio-artefacts/releases/download/v0.1.13.10}"
EVO_BUNDLE_VERSION="${EVO_BUNDLE_VERSION:-0.1.13}"
EVO_INSTALL_MUSIC_LIBRARY="${EVO_INSTALL_MUSIC_LIBRARY:-1}"
EVO_INSTALL_EVIDENCE_OUT="${EVO_INSTALL_EVIDENCE_OUT:-}"
EVO_ACCEPTANCE_SIGNING_KEY="${EVO_ACCEPTANCE_SIGNING_KEY:-}"

# -------- Argument parsing --------
MODE="install"
KEEP_MUSIC=0
# Where --keep-music sets the library aside: a fixed path outside
# /var/lib/evo (which the wipe removes), never taken from the
# environment.
KEEP_MUSIC_DIR="/var/lib/evo/music"
KEEP_MUSIC_ASIDE="/var/lib/evo-music-aside"
KEEP_MUSIC_IS_ASIDE=0
KEEP_MUSIC_RECORD_LEFT=0
PIECE=""
PIECE_VERSION=""
# Flags relayed to bootstrap.sh's placement primitive. evo-
# install.sh delegates ALL /etc placement (asound.conf,
# sudoers, systemd drop-ins, mpd include, plugins.d defaults,
# trust roots, asound.d, modder dirs) to bootstrap.sh — these
# variables travel with the call. Empty values are dropped at
# call time; bootstrap.sh applies its own per-flag defaults.
EVO_INSTALL_AUDIO_CARD=""
MULTIROOM_ROLE=""
MULTIROOM_GROUP_ID=""
MULTIROOM_SOURCE_PCM=""
MULTIROOM_ALSA_PCM=""
MULTIROOM_GROUP_MEMBERS=""
MULTIROOM_GROUP_MEMBER_ADDRESSES=""
print_usage() {
    # The whole header comment: from line 2 to the line before `set -e`.
    sed -n '2,/^set -euo pipefail/{/^set -euo pipefail/!p}' "$0" >&2
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --mode=*)
            MODE="${1#--mode=}"
            shift
            ;;
        --mode)
            if [[ $# -lt 2 ]]; then
                echo "FAIL: --mode requires a value" >&2
                exit 1
            fi
            MODE="$2"
            shift 2
            ;;
        --keep-music)
            KEEP_MUSIC=1
            shift
            ;;
        --piece)
            PIECE="$2"; shift 2 ;;
        --piece=*)
            PIECE="${1#--piece=}"; shift ;;
        --version)
            PIECE_VERSION="$2"; shift 2 ;;
        --version=*)
            PIECE_VERSION="${1#--version=}"; shift ;;
        --card)
            EVO_INSTALL_AUDIO_CARD="$2" ; shift 2 ;;
        --card=*)
            EVO_INSTALL_AUDIO_CARD="${1#--card=}" ; shift ;;
        --multiroom-role)
            MULTIROOM_ROLE="$2" ; shift 2 ;;
        --multiroom-role=*)
            MULTIROOM_ROLE="${1#--multiroom-role=}" ; shift ;;
        --multiroom-group-id)
            MULTIROOM_GROUP_ID="$2" ; shift 2 ;;
        --multiroom-group-id=*)
            MULTIROOM_GROUP_ID="${1#--multiroom-group-id=}" ; shift ;;
        --multiroom-source-pcm)
            MULTIROOM_SOURCE_PCM="$2" ; shift 2 ;;
        --multiroom-source-pcm=*)
            MULTIROOM_SOURCE_PCM="${1#--multiroom-source-pcm=}" ; shift ;;
        --multiroom-alsa-pcm)
            MULTIROOM_ALSA_PCM="$2" ; shift 2 ;;
        --multiroom-alsa-pcm=*)
            MULTIROOM_ALSA_PCM="${1#--multiroom-alsa-pcm=}" ; shift ;;
        --multiroom-group-members)
            MULTIROOM_GROUP_MEMBERS="$2" ; shift 2 ;;
        --multiroom-group-members=*)
            MULTIROOM_GROUP_MEMBERS="${1#--multiroom-group-members=}" ; shift ;;
        --multiroom-group-member-addresses)
            MULTIROOM_GROUP_MEMBER_ADDRESSES="$2" ; shift 2 ;;
        --multiroom-group-member-addresses=*)
            MULTIROOM_GROUP_MEMBER_ADDRESSES="${1#--multiroom-group-member-addresses=}" ; shift ;;
        -h|--help)
            print_usage
            exit 0
            ;;
        *)
            echo "FAIL: unknown argument: $1" >&2
            print_usage
            exit 1
            ;;
    esac
done

if [[ -n "${PIECE}" ]]; then
    if [[ -z "${PIECE_VERSION}" ]]; then
        echo "FAIL: --piece requires --version" >&2
        exit 1
    fi
    SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    exec bash "${SCRIPT_DIR}/apply-piece.sh" --piece "${PIECE}" --version "${PIECE_VERSION}"
fi

case "${MODE}" in
    install|reinstall|upgrade|wipe-config|wipe-user-data) ;;
    *)
        echo "FAIL: invalid --mode='${MODE}' (expected install|reinstall|upgrade|wipe-config|wipe-user-data)" >&2
        exit 1
        ;;
esac

# --keep-music belongs to the reinstall alone. Every other mode is
# refused here, before any check of the host.
if [[ "${KEEP_MUSIC}" == "1" && "${MODE}" != "reinstall" ]]; then
    echo "FAIL: --keep-music is valid only with --mode=reinstall (got --mode=${MODE})" >&2
    exit 1
fi

PRIMITIVE_ID=""
case "${MODE}" in
    install)         PRIMITIVE_ID="p1_full_initial_setup" ;;
    reinstall)       PRIMITIVE_ID="p2_full_wipe_and_reinstall"
                     if [[ "${KEEP_MUSIC}" == "1" ]]; then PRIMITIVE_ID="p2k_full_reinstall_keeping_music"; fi ;;
    upgrade)         PRIMITIVE_ID="p5_in_place_upgrade" ;;
    wipe-config)     PRIMITIVE_ID="p3_config_wipe_preserving_music" ;;
    wipe-user-data)  PRIMITIVE_ID="p4_user_data_full_vacuum" ;;
esac

# --mode=upgrade replaces an installed player in place. A host that has
# no Evo has nothing to upgrade, and the first install belongs to
# --mode=install. The check reads four paths; ROOT is empty on a host
# and a fixture directory in the regression test. It returns non-zero
# and prints what is missing; the caller exits.
upgrade_installed_check() {
    local root="${1:-}" missing="" p
    for p in /opt/evo/bin/evo-device-audio /etc/systemd/system/evo.service /etc/evo /var/lib/evo; do
        case "${p}" in
            /opt/evo/bin/evo-device-audio) [[ -x "${root}${p}" ]] || missing+=" ${p}" ;;
            /etc/systemd/system/evo.service) [[ -f "${root}${p}" ]] || missing+=" ${p}" ;;
            *) [[ -d "${root}${p}" ]] || missing+=" ${p}" ;;
        esac
    done
    if [[ -n "${missing}" ]]; then
        echo "FAIL: Evo is not installed on this host (missing:${missing})" >&2
        echo "      --mode=upgrade replaces an installed player in place; nothing has been changed." >&2
        echo "      A host with no Evo takes --mode=install." >&2
        return 1
    fi
    return 0
}

# -------- Pre-flight: hostname sanity --------
# Every device-identity surface on the LAN — the SMB `netbios
# name` in `/etc/samba/smb.conf`, the mDNS instance name, the
# UI's "Device name" field — derives from the OS hostname
# (`/proc/sys/kernel/hostname`). A fleet of devices that all
# ship with the same generic image-baked hostname
# (`raspberrypi`, `debian`, `nuc`, `localhost`) collide on the
# subnet: NetBIOS name registration refuses the second and
# third to try. Refuse to proceed if the hostname is generic;
# the operator sets a unique one via `hostnamectl set-hostname
# <name>` before re-running. `EVO_INSTALL_ALLOW_GENERIC_HOSTNAME=1`
# is an explicit override for image-build and CI paths that
# know they'll set the hostname later; it MUST NEVER be set
# on a device the operator is bringing up.
current_hostname="$(cat /proc/sys/kernel/hostname 2>/dev/null || true)"
case "${current_hostname}" in
    ""|localhost|localhost.localdomain|raspberrypi|debian|ubuntu|nuc)
        if [[ "${EVO_INSTALL_ALLOW_GENERIC_HOSTNAME:-0}" != "1" ]]; then
            echo "FAIL: hostname is generic ('${current_hostname}')." >&2
            echo "      Every device-identity surface (SMB netbios name," >&2
            echo "      mDNS instance name, UI 'Device name') derives from" >&2
            echo "      /proc/sys/kernel/hostname. A fleet of devices with the" >&2
            echo "      same generic hostname collides on the LAN — the first" >&2
            echo "      to register wins, the rest go invisible." >&2
            echo "" >&2
            echo "      Set a unique hostname first, then re-run:" >&2
            echo "        sudo hostnamectl set-hostname <unique-name>" >&2
            echo "" >&2
            echo "      Then:" >&2
            echo "        sudo bash $0 --mode=${MODE}" >&2
            exit 1
        fi
        echo "WARN: proceeding with generic hostname='${current_hostname}'" >&2
        echo "      because EVO_INSTALL_ALLOW_GENERIC_HOSTNAME=1 is set." >&2
        echo "      Set a real hostname before the device joins any LAN." >&2
        ;;
esac

# -------- Pre-flight: root --------
if [[ "$(id -u)" -ne 0 ]]; then
    echo "FAIL: evo-install.sh must run as root (sudo bash $0)" >&2
    exit 1
fi

# -------- Pre-flight: installed (upgrade only) --------
# Before the tool step, which may install packages: a refused upgrade
# changes nothing on the host.
if [[ "${MODE}" == "upgrade" ]]; then
    upgrade_installed_check "" || exit 1
fi

# -------- Pre-flight: required tools --------
#
# The installer's own tools. A host that lacks one is given the package
# that provides it, not refused: a minimal Debian base has no openssl and
# may have no curl. The package is named here, next to the tool, and is
# installed before anything on the device is touched. An installer that
# cannot install a package (no apt-get, no network) still stops here, with
# the tool named, before it has changed anything.
need_tool() {
    local tool="$1" pkg
    if command -v "${tool}" >/dev/null 2>&1; then
        return 0
    fi
    case "${tool}" in
        curl)            pkg="curl" ;;
        tar)             pkg="tar" ;;
        gzip)            pkg="gzip" ;;
        openssl)         pkg="openssl" ;;
        sha256sum|install) pkg="coreutils" ;;
        systemctl)       pkg="systemd" ;;
        find)            pkg="findutils" ;;
        sed)             pkg="sed" ;;
        *)               pkg="" ;;
    esac
    if [[ -n "${pkg}" ]] && command -v apt-get >/dev/null 2>&1; then
        echo "  required tool ${tool} missing — installing ${pkg}"
        DEBIAN_FRONTEND=noninteractive apt-get update -qq >/dev/null 2>&1 || true
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "${pkg}" >/dev/null 2>&1 || true
    fi
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "FAIL: required tool missing: ${tool}${pkg:+ (package ${pkg} could not be installed)}" >&2
        exit 1
    fi
}
need_tool curl
need_tool tar
need_tool gzip
need_tool openssl
need_tool sha256sum
need_tool systemctl
need_tool install
need_tool find
need_tool sed

# -------- Resolve service user --------
SERVICE_USER="${EVO_SERVICE_USER:-}"
if [[ -z "${SERVICE_USER}" && -n "${SUDO_USER:-}" && "${SUDO_USER}" != "root" ]]; then
    SERVICE_USER="${SUDO_USER}"
fi
if [[ -z "${SERVICE_USER}" ]]; then
    SERVICE_USER="$(awk -F: '$3 >= 1000 && $3 < 65000 {print $1; exit}' /etc/passwd)"
fi
if [[ -z "${SERVICE_USER}" ]] || ! id "${SERVICE_USER}" >/dev/null 2>&1; then
    echo "FAIL: could not resolve service user (set EVO_SERVICE_USER=<name>)" >&2
    exit 1
fi

# -------- Detect architecture --------
case "$(uname -m)" in
    x86_64) ARCH="x86_64-unknown-linux-gnu" ;;
    aarch64) ARCH="aarch64-unknown-linux-gnu" ;;
    armv7l) ARCH="armv7-unknown-linux-gnueabihf" ;;
    *)
        echo "FAIL: unsupported architecture: $(uname -m)" >&2
        exit 1
        ;;
esac

# -------- Bundle path resolution --------
BUNDLE_NAME="evo-device-audio-${ARCH}-${EVO_BUNDLE_VERSION}.tar.gz"
BUNDLE_URL="${EVO_BUNDLE_URL_BASE}/${BUNDLE_NAME}"
BUNDLE_SIG_URL="${BUNDLE_URL}.sig"

START_NS="$(date -u +%s%N)"
START_UTC="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

echo "=== evo-install.sh ==="
echo "Mode:          ${MODE} (${PRIMITIVE_ID})"
if [[ "${KEEP_MUSIC}" == "1" ]]; then
    echo "Keep music:    yes (${KEEP_MUSIC_DIR} is set aside and put back)"
fi
if [[ "${MODE}" == "upgrade" ]]; then
    echo "Upgrade:       in place (settings, credentials, pairing, household, queue and the music library stay)"
fi
echo "Architecture:  ${ARCH}"
echo "Bundle URL:    ${BUNDLE_URL}"
echo "Service user:  ${SERVICE_USER}"
echo "Music library: $([[ ${EVO_INSTALL_MUSIC_LIBRARY} != 0 ]] && echo create-or-preserve || echo skip)"
echo ""

# -------- Defensive housekeeping (after the bundle is verified) --------
#
# Any daemon whose config gets rewritten by bootstrap.sh must be
# stopped BEFORE we touch its config, and any prior evo-include
# block left over from an earlier install must be stripped BEFORE
# we enable that daemon in Step 3 — otherwise the daemon reads a
# transient state (evo include line present, target file not yet
# written) and exits, which the parity gate reports as an admission
# refusal even though the state is a mid-install artefact, not a
# runtime defect.
#
# mpd is the canonical case: /etc/mpd.conf carries an
# `include "/etc/evo/mpd.conf"` block added by bootstrap.sh Step 5.
# On a re-install (or on a rig where a prior install left the
# include line but /etc/evo/ was cleaned externally), mpd starts
# up before bootstrap.sh recreates /etc/evo/mpd.conf and dies on
# the missing include target. Stop + strip up front so the flow
# is idempotent against any prior-evo residue.
#
# This runs only after the bundle has been fetched, extracted and
# shown complete (extract_bundle). It changes the host: it stops mpd
# and removes the evo config it finds. A refusal before that point
# (an unreachable bundle, a bad signature, an incomplete bundle) must
# leave the host as it was, so nothing here may run earlier.
preflight_housekeeping() {
    echo "[pre-flight] housekeeping (stop mpd + strip prior evo residue) ..."
    # Only mpd is stopped here. mpd is the sole daemon whose config
    # bootstrap.sh mutates in a way that requires a running instance
    # to be reloaded (the include line for /etc/evo/mpd.conf is
    # consulted on every mpd start; a live instance holding a stale
    # view of an already-rewritten /etc/mpd.conf plus a not-yet-written
    # /etc/evo/mpd.conf is the concrete race we saw in the field).
    # smbd / nmbd / avahi-daemon do NOT need stopping here: the parity
    # gate in Step 3 enables+starts them if plugin declarations require
    # them, and stopping them defensively would leave them inactive
    # when parity doesn't fire (e.g. if the plugin declaration path is
    # a no-op on this run).
    if command -v systemctl >/dev/null 2>&1; then
        if systemctl is-active --quiet mpd.service 2>/dev/null; then
            systemctl stop mpd.service >/dev/null 2>&1 || true
            echo "  stopped mpd.service"
        fi
    fi
    if [[ -f /etc/mpd.conf ]] \
        && grep -q '^# >>> evo-device-audio (bootstrap.sh) — DO NOT EDIT >>>$' /etc/mpd.conf 2>/dev/null; then
        sed -i '/^# >>> evo-device-audio (bootstrap.sh) — DO NOT EDIT >>>$/,/^# <<< evo-device-audio (bootstrap.sh) — DO NOT EDIT <<<$/d' /etc/mpd.conf
        echo "  stripped prior evo-include block from /etc/mpd.conf"
    fi
    # /etc/asound.conf: if the shipped file is the evo one (identified by
    # the first-line header bootstrap.sh writes), remove it plus the
    # whole /etc/asound.d/ tree. bootstrap.sh Step 6 restores both
    # cleanly. A partial /etc/asound.d/ (e.g. evo-options.conf wiped by
    # external cleanup but zz-evo-*.conf still present) makes
    # /etc/asound.conf's include lines refer to missing files, which
    # breaks `aplay -l` and blocks the DAC-detection step.
    if [[ -f /etc/asound.conf ]] \
        && head -1 /etc/asound.conf 2>/dev/null | grep -q 'Modular ALSA pipeline definition for evo-device-audio'; then
        rm -f /etc/asound.conf
        echo "  removed prior evo /etc/asound.conf (bootstrap will restore)"
    fi
    if [[ -d /etc/asound.d ]]; then
        local _f _removed_asound_d=0
        for _f in /etc/asound.d/*evo*.conf; do
            [[ -e "$_f" ]] || continue
            rm -f "$_f"
            _removed_asound_d=$((_removed_asound_d + 1))
        done
        if (( _removed_asound_d > 0 )); then
            echo "  removed ${_removed_asound_d} prior evo /etc/asound.d/ drop-in(s)"
        fi
        unset _f _removed_asound_d
    fi
    echo ""
}

# -------- Pre-flight: install system packages --------
#
# Compulsory OS-dependency provisioning. The framework's install
# contract (evo-plugin-tool install + steward admission) both
# enforce the parity gate: has_os_dependencies=true + any absent
# required_binary = HARD FAIL. This distribution installer is
# the Strategy A owner that BRINGS the packages so admission and
# tool-install both find every binary present. Absence of a
# required binary after apt-install runs is a failed install.
#
# The mapping below mirrors the SDK's binary→package registry
# (`evo_plugin_sdk::privileges::DistroFamily::binary_to_package`).
# Keep the two in sync when adding a new binary.

debian_package_for_binary() {
    case "$1" in
        aplay|amixer)        echo "alsa-utils" ;;
        mpc)                 echo "mpc" ;;
        mpd)                 echo "mpd" ;;
        curl)                echo "curl" ;;
        ffmpeg)              echo "ffmpeg" ;;
        systemctl)           echo "systemd" ;;
        # The systemd command-line tools live in the `systemd`
        # package on Debian 12 and 13: timezone (identity.locale),
        # hostname (network.smb-server), the journal and the
        # transient-unit mount path (network.shares).
        timedatectl|hostnamectl|journalctl) echo "systemd" ;;
        systemd-run|systemd-mount|systemd-umount) echo "systemd" ;;
        nmcli)               echo "network-manager" ;;
        iw)                  echo "iw" ;;
        rfkill)              echo "rfkill" ;;
        smbclient)           echo "smbclient" ;;
        mount.cifs)          echo "cifs-utils" ;;
        mount.nfs)           echo "nfs-common" ;;
        # showmount (NFS export discovery) ships in nfs-common with
        # the mount helper.
        showmount)           echo "nfs-common" ;;
        # fuser names the holder of a busy mount (storage.usb,
        # network.shares). It is `psmisc`, which a minimal image
        # does not carry.
        fuser)               echo "psmisc" ;;
        # visudo checks a sudoers drop-in before the updater helper
        # installs it; it ships in the sudo package.
        visudo)              echo "sudo" ;;
        # bluetoothctl is the BlueZ client and the one BlueZ binary
        # on PATH (bluetoothd lives under /usr/libexec). The Bluetooth
        # sink declares it as the witness that the `bluez` package,
        # which carries the stack it talks to, is installed.
        bluetoothctl)        echo "bluez" ;;
        avahi-browse)        echo "avahi-utils" ;;
        # avahi-daemon is the mDNS responder itself; declared as a
        # required_binary by network.smb-server (for _smb._tcp
        # advertisement) and network.shares (as a stronger
        # guarantee than avahi-utils' Recommends: avahi-daemon).
        # Debian's `avahi-utils` package lists `avahi-daemon` as
        # Recommends, not Depends, so a host installed with
        # --no-install-recommends will admit the plugin (avahi-
        # browse is on PATH) but the daemon will not be running.
        # Mapping the binary to its own package forces the parity
        # gate to apt-install it explicitly.
        avahi-daemon)        echo "avahi-daemon" ;;
        smbd)                echo "samba" ;;
        # nmbd is the NetBIOS name server; ships in the same
        # `samba` package as smbd but is a separately-managed
        # unit (nmbd.service). Declaring it as a distinct
        # required_binary makes the network.smb-server plugin's
        # dependency on NetBIOS name-registration explicit and
        # symmetric with smbd; the parity gate dedupes the
        # package so `samba` is still apt-installed once.
        nmbd)                echo "samba" ;;
        testparm|smbpasswd)  echo "samba-common-bin" ;;
        sudo)                echo "sudo" ;;
        tee|cat)             echo "coreutils" ;;
        # storage.usb plugin: block-device enumeration + repair
        # matrix. bootstrap.sh Step 1g apt-installs the same set
        # at install time; these mappings let the installer's
        # per-plugin package-parity check see them.
        lsblk|findmnt|blockdev)    echo "util-linux" ;;
        fsck.vfat)                 echo "dosfstools" ;;
        fsck.exfat)                echo "exfatprogs" ;;
        ntfs-3g|ntfsfix)           echo "ntfs-3g" ;;
        e2fsck)                    echo "e2fsprogs" ;;
        eject)                     echo "eject" ;;
        evo-*)               echo "PLUGIN_PROVIDED" ;;
        *)                   echo "" ;;
    esac
}

# Extract every required_binary name from a plugin's privileges.yaml.
# Reads the block bounded by ^required_binaries: through the next
# top-level key. Emits one binary name per line; empty output when
# the plugin has an empty required_binaries vector.
extract_required_binaries() {
    local yaml_path="$1"
    awk '
        /^required_binaries:/ { in_block=1; next }
        in_block && /^[a-z_][a-z_0-9]*:/ && !/^required_binaries:/ { in_block=0 }
        in_block && /^[[:space:]]*-[[:space:]]*name:/ {
            sub(/^[[:space:]]*-[[:space:]]*name:[[:space:]]*/, "")
            gsub(/[[:space:]]+$/, "")
            print
        }
    ' "$yaml_path"
}

# Read has_os_dependencies from a privileges.yaml. Emits `true`,
# `false`, or empty (schema-invalid record; treated as failure by
# the caller).
extract_has_os_dependencies() {
    local yaml_path="$1"
    awk '
        /^has_os_dependencies:[[:space:]]*/ {
            sub(/^has_os_dependencies:[[:space:]]*/, "")
            gsub(/[[:space:]]+$/, "")
            print
            exit
        }
    ' "$yaml_path"
}

# Extract every required_system_services unit name from a
# plugin's privileges.yaml. Reads the block bounded by
# ^required_system_services: through the next top-level key.
# Emits one unit name per line; empty output when the plugin
# has an empty required_system_services vector. Recognises the
# YAML shape `- unit.service` (list of strings, per the
# privileges v1.0 schema).
extract_required_system_services() {
    local yaml_path="$1"
    awk '
        /^required_system_services:/ { in_block=1; next }
        in_block && /^[a-z_][a-z_0-9]*:/ && !/^required_system_services:/ { in_block=0 }
        in_block && /^[[:space:]]*-[[:space:]]/ {
            sub(/^[[:space:]]*-[[:space:]]+/, "")
            gsub(/[[:space:]]+$/, "")
            gsub(/[\"'\'']/, "")
            print
        }
    ' "$yaml_path"
}

ensure_system_packages() {
    # Baseline packages the reference distribution needs regardless
    # of which plugins are bundled: the framework depends on
    # network-manager for LAN control regardless of the network
    # plugin's admission, and mpd + mpc + alsa-utils are the
    # audio-reference bundle's steady-state runtime.
    local pkgs_needed=()
    local pkg
    # procps (pkill, which stops a prior steward's plugins) and kmod
    # (modprobe and lsmod, which load the Loopback module) are the
    # installer's own tools, absent from a minimal base.
    for pkg in mpd alsa-utils mpc network-manager procps kmod; do
        if ! dpkg -s "${pkg}" >/dev/null 2>&1; then
            pkgs_needed+=("${pkg}")
        fi
    done

    # Walk every bundled plugin's privileges.yaml. For each plugin
    # that declares has_os_dependencies:true, resolve every
    # required_binaries[].name → providing package via the mapping
    # above and add unique packages to pkgs_needed. Refuse install
    # HARD if any plugin's privileges.yaml is unreadable or its
    # has_os_dependencies flag is absent — the SDK requires the
    # field and the parity gate reads it first.
    local plugin_dir yaml_path plugin_id has_deps binary pkg_name
    if [[ -d "${STAGE_DIR}/plugins" ]]; then
        for plugin_dir in "${STAGE_DIR}/plugins/"*/; do
            [[ -d "${plugin_dir}" ]] || continue
            # Skip non-bundle plugin subtrees: some in-process
            # plugins (network.shares, network.smb-server) live
            # under `plugins/<id>/dist/` for their distribution-
            # tier artefacts (wrappers + sudoers templates) but
            # do NOT ship an OOP bundle (no manifest.toml + no
            # plugin.bin at the plugin dir root). Only walk
            # directories that carry a manifest — those are the
            # OOP bundles the preflight is meant to enforce.
            if [[ ! -f "${plugin_dir}manifest.toml" ]]; then
                continue
            fi
            yaml_path="${plugin_dir}privileges.yaml"
            plugin_id="$(basename "${plugin_dir%/}")"
            if [[ ! -f "${yaml_path}" ]]; then
                echo "FAIL: plugin ${plugin_id} missing privileges.yaml — every bundled plugin MUST ship its privileges contract" >&2
                exit 5
            fi
            has_deps="$(extract_has_os_dependencies "${yaml_path}")"
            if [[ -z "${has_deps}" ]]; then
                echo "FAIL: plugin ${plugin_id} privileges.yaml has no has_os_dependencies field (compulsory per schema v1.0)" >&2
                exit 5
            fi
            if [[ "${has_deps}" != "true" ]]; then
                continue
            fi
            while IFS= read -r binary; do
                [[ -n "${binary}" ]] || continue
                pkg_name="$(debian_package_for_binary "${binary}")"
                if [[ -z "${pkg_name}" ]]; then
                    echo "FAIL: plugin ${plugin_id} declares required_binary '${binary}' with no debian package mapping in evo-install.sh — extend debian_package_for_binary() before shipping" >&2
                    exit 5
                fi
                # PLUGIN_PROVIDED is the sentinel for binaries the
                # plugin's own dist tree installs (typically at
                # /usr/local/bin/), not from an external apt
                # package. Bootstrap places them during Step 3
                # apply; admission-time PPAG re-verifies. Skip the
                # apt-install accumulator so we don't try to fetch
                # a package that does not exist upstream.
                if [[ "${pkg_name}" == "PLUGIN_PROVIDED" ]]; then
                    continue
                fi
                if ! dpkg -s "${pkg_name}" >/dev/null 2>&1; then
                    if ! printf '%s\n' "${pkgs_needed[@]}" | grep -qxF "${pkg_name}"; then
                        pkgs_needed+=("${pkg_name}")
                    fi
                fi
            done < <(extract_required_binaries "${yaml_path}")
        done
    fi

    if [[ ${#pkgs_needed[@]} -gt 0 ]]; then
        echo "  installing: ${pkgs_needed[*]}"
        DEBIAN_FRONTEND=noninteractive apt-get update -qq
        if ! DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "${pkgs_needed[@]}"; then
            echo "FAIL: apt-get install of ${pkgs_needed[*]} did not succeed — plugin prerequisites are unmet; refusing to promote a bundle whose admission would fail" >&2
            exit 6
        fi
    fi

    # Enable + start every declared required_system_services unit.
    # A plugin that declares `avahi-daemon.service` and shells out
    # to `avahi-browse` cannot succeed if the daemon is not
    # running, even when the binary is present. Symmetric with
    # the steward's admission-time parity gate: install brings the
    # units up; admission refuses if the units are down.
    local unit
    if [[ -d "${STAGE_DIR}/plugins" ]]; then
        for plugin_dir in "${STAGE_DIR}/plugins/"*/; do
            [[ -d "${plugin_dir}" ]] || continue
            # Skip non-bundle plugin subtrees (in-process plugins
            # whose only bundle-side presence is a `dist/`
            # sub-tree with wrappers + sudoers templates).
            [[ -f "${plugin_dir}manifest.toml" ]] || continue
            yaml_path="${plugin_dir}privileges.yaml"
            plugin_id="$(basename "${plugin_dir%/}")"
            has_deps="$(extract_has_os_dependencies "${yaml_path}")"
            [[ "${has_deps}" == "true" ]] || continue
            while IFS= read -r unit; do
                [[ -n "${unit}" ]] || continue
                if ! systemctl enable --now "${unit}" >/dev/null 2>&1; then
                    echo "FAIL: plugin ${plugin_id} declares required_system_service '${unit}' but systemctl enable --now failed — plugin cannot admit; refusing to proceed" >&2
                    systemctl status --no-pager "${unit}" >&2 || true
                    exit 8
                fi
            done < <(extract_required_system_services "${yaml_path}")
        done
    fi

    # Post-install verification: after apt-install + systemctl
    # enable --now runs, every plugin that declared
    # has_os_dependencies:true MUST see every required_binary on
    # PATH AND every required_system_services unit active. This
    # closes the parity contract on the distribution-installer
    # side. Steward admission runs the same gate independently as
    # a symmetric check.
    if [[ -d "${STAGE_DIR}/plugins" ]]; then
        for plugin_dir in "${STAGE_DIR}/plugins/"*/; do
            [[ -d "${plugin_dir}" ]] || continue
            [[ -f "${plugin_dir}manifest.toml" ]] || continue
            yaml_path="${plugin_dir}privileges.yaml"
            plugin_id="$(basename "${plugin_dir%/}")"
            has_deps="$(extract_has_os_dependencies "${yaml_path}")"
            [[ "${has_deps}" == "true" ]] || continue
            while IFS= read -r binary; do
                [[ -n "${binary}" ]] || continue
                # PLUGIN_PROVIDED wrappers (evo-smb-user-sync,
                # evo-usb-mount, …) are installed by bootstrap
                # Step 1* which runs at install Step 6 — after
                # this parity check. Skip them here; the
                # steward's admission-time PPAG at Step 7 covers
                # them symmetrically once bootstrap has placed
                # the wrapper on PATH.
                local pkg_name
                pkg_name="$(debian_package_for_binary "${binary}")"
                if [[ "${pkg_name}" == "PLUGIN_PROVIDED" ]]; then
                    continue
                fi
                if ! command -v "${binary}" >/dev/null 2>&1; then
                    echo "FAIL: plugin ${plugin_id} declares required_binary '${binary}' but it is absent from PATH after apt-install — the parity gate would refuse admission; refusing to proceed" >&2
                    exit 7
                fi
            done < <(extract_required_binaries "${yaml_path}")
            while IFS= read -r unit; do
                [[ -n "${unit}" ]] || continue
                if ! systemctl is-active --quiet "${unit}"; then
                    echo "FAIL: plugin ${plugin_id} declares required_system_service '${unit}' but it is not active after enable --now — the parity gate would refuse admission; refusing to proceed" >&2
                    exit 9
                fi
            done < <(extract_required_system_services "${yaml_path}")
        done
    fi
}

# -------- Stage dir lifecycle --------
WORK_DIR=""
STAGE_DIR=""
init_work_dir() {
    WORK_DIR="$(mktemp -d -t evo-install.XXXXXX)"
    STAGE_DIR="${WORK_DIR}/stage"
    mkdir -p "${STAGE_DIR}"
    trap installer_exit EXIT
}

# -------- Fetch + verify the bundle --------
BUNDLE_PATH=""
BUNDLE_SIG_PATH=""
BUNDLE_SHA256=""
BUNDLE_SIZE=0

fetch_and_verify_bundle() {
    BUNDLE_PATH="${WORK_DIR}/${BUNDLE_NAME}"
    BUNDLE_SIG_PATH="${BUNDLE_PATH}.sig"
    local trust_root_path="${WORK_DIR}/trust-root.pem"
    if ! curl -fsSL --connect-timeout 10 --max-time 600 -o "${BUNDLE_PATH}" "${BUNDLE_URL}"; then
        echo "FAIL: fetch ${BUNDLE_URL} failed" >&2
        exit 2
    fi
    if ! curl -fsSL --connect-timeout 10 --max-time 60 -o "${BUNDLE_SIG_PATH}" "${BUNDLE_SIG_URL}"; then
        echo "FAIL: fetch ${BUNDLE_SIG_URL} failed" >&2
        exit 2
    fi
    BUNDLE_SHA256="$(sha256sum "${BUNDLE_PATH}" | awk '{print $1}')"
    BUNDLE_SIZE="$(stat -c %s "${BUNDLE_PATH}")"
    printf '%s\n' "${EVO_BUNDLE_TRUST_ROOT_PEM}" > "${trust_root_path}"
    if ! openssl pkeyutl -verify \
            -pubin -inkey "${trust_root_path}" \
            -rawin -in "${BUNDLE_PATH}" \
            -sigfile "${BUNDLE_SIG_PATH}" >/dev/null 2>&1; then
        echo "FAIL: signature does not verify against pinned trust root" >&2
        exit 3
    fi
}

extract_bundle() {
    tar -C "${STAGE_DIR}" -xzf "${BUNDLE_PATH}"
    if [[ ! -f "${STAGE_DIR}/bundle-manifest.toml" ]]; then
        echo "FAIL: bundle missing bundle-manifest.toml" >&2
        exit 4
    fi
    if [[ ! -x "${STAGE_DIR}/bin/evo-device-audio" ]]; then
        echo "FAIL: bundle missing bin/evo-device-audio" >&2
        exit 4
    fi
    verify_staged_tree_complete
}

# The bundle must hold every path the placement steps exit on, and it
# is checked here, before any mode removes anything. wipe_config and
# wipe_full delete /opt/evo and /etc/evo; bootstrap.sh and
# install-updater.sh read the extracted tree only afterwards and exit
# on a missing file, which leaves a box with no steward and no config.
#
# One list: the bundle carries its own check-staged-tree.sh, and this
# runs it against the tree it came with, so the requirements are the
# ones the bundle's own bootstrap.sh was cut against. A bundle without
# the script is refused, not waved through. There is no switch: the
# EVO_INSTALL_* flags skip a step on a box, they do not excuse a short
# bundle.
#
# The bundle also records which operator-surface units it can place.
# A bundle that carried the UI runtime or the kiosk installer must end
# with evo-ui / evo-kiosk active; "absent" is a pass only for a bundle
# that never held them. The post-condition reads these two flags.
UI_RUNTIME_IN_BUNDLE=0
KIOSK_INSTALLER_IN_BUNDLE=0
verify_staged_tree_complete() {
    local checker="${STAGE_DIR}/dist/scripts/check-staged-tree.sh"
    if [[ ! -f "${checker}" ]]; then
        echo "FAIL: bundle carries no dist/scripts/check-staged-tree.sh; it cannot be" >&2
        echo "      shown complete, and nothing has been removed from this box" >&2
        exit 4
    fi
    if ! bash "${checker}" --root "${STAGE_DIR}" --target "${ARCH}" >&2; then
        echo "FAIL: the extracted bundle is missing paths the placement steps exit on;" >&2
        echo "      nothing has been removed from this box (/etc/evo and /opt/evo are intact)" >&2
        exit 4
    fi
    [[ -f "${STAGE_DIR}/ui-runtime/evo-ui-runtime" ]] && UI_RUNTIME_IN_BUNDLE=1
    [[ -f "${STAGE_DIR}/layers/evo-kiosk-eng/scripts/install/install.sh" ]] && KIOSK_INSTALLER_IN_BUNDLE=1
    return 0
}

# -------- Music library hash discipline --------
# Preserve-music is a local-library contract. USB volumes and
# NAS/SMB/NFS adopts under music/USB and music/NAS are other
# filesystems: wipe-config does not write them, and hashing
# them makes MUSIC_HASH_PRESERVED a race against the NAS.
# `find -xdev` keeps the snapshot on the filesystem that
# holds the music root (INTERNAL and any local files there).
snapshot_music_hashes() {
    local root="$1"
    if [[ -z "${root}" ]]; then
        echo "no_music_library"
        return 0
    fi
    if [[ -d "${root}" ]]; then
        local count
        count="$(find "${root}" -xdev -type f 2>/dev/null | wc -l)"
        printf '  local music files (this filesystem only): %s\n' "${count}" >&2
        find "${root}" -xdev -type f -print0 2>/dev/null \
            | sort -z | xargs -0 -r sha256sum 2>/dev/null \
            | sha256sum | awk '{print $1}'
    else
        echo "no_music_library"
    fi
}

# -------- Reinstall that keeps the music (--keep-music) --------
# The library is moved aside by rename on its own filesystem (nothing
# is copied), the machine is returned to vanilla and reinstalled, and
# the library is moved back. The hash taken before the move must equal
# the hash taken after the move back, or the run fails. The constants
# are declared with the arguments above.

# A recorded hash is usable when it names a hashed library. An empty
# value and the no-library marker are not a hash.
keep_music_hash_usable() {
    local hash="${1:-}"
    [[ -n "${hash}" && "${hash}" != "no_music_library" ]]
}

# 0 only when the hash before the move is usable and the hash after the
# move back is identical to it. A missing hash on either side fails.
keep_music_hash_ok() {
    local pre="${1:-}" post="${2:-}"
    keep_music_hash_usable "${pre}" || return 1
    keep_music_hash_usable "${post}" || return 1
    [[ "${pre}" == "${post}" ]]
}

# Prints fresh | resume | conflict.
#   resume   a library is already set aside (an earlier run stopped
#            before putting it back) and the live music dir holds no
#            files: this run puts the saved library back.
#   conflict the saved library and the live music dir both hold files,
#            or the saved library has no hash record: refuse.
#   fresh    nothing is set aside. A hash record left without a saved
#            library (a run that stopped before the move, or after the
#            move back) is fresh only while the live library still
#            matches that record; otherwise it is a conflict.
keep_music_aside_state() {
    local music="$1" aside="$2" live
    if [[ -e "${aside}/tree" ]]; then
        if [[ ! -s "${aside}/pre-hash" ]]; then
            echo conflict
            return 0
        fi
        live="$(find "${music}" -xdev -type f -print -quit 2>/dev/null || true)"
        if [[ -z "${live}" ]]; then
            echo resume
        else
            echo conflict
        fi
        return 0
    fi
    if [[ -s "${aside}/pre-hash" ]]; then
        if [[ "$(snapshot_music_hashes "${music}" 2>/dev/null)" == "$(<"${aside}/pre-hash")" ]]; then
            echo fresh
        else
            echo conflict
        fi
        return 0
    fi
    echo fresh
}

# The library must be renameable onto the aside parent's filesystem and
# must not be, or sit under, a mount of its own.
keep_music_preflight_fresh() {
    local music="$1" aside="$2" state parent
    state="$(dirname "${music}")"
    parent="$(dirname "${aside}")"
    if [[ -L "${music}" ]]; then
        echo "FAIL: ${music} is a symlink; --keep-music keeps a library that lives there, not one it points to" >&2
        return 1
    fi
    if [[ ! -d "${music}" ]]; then
        echo "FAIL: no music library at ${music}; there is nothing to keep (use --mode=reinstall)" >&2
        return 1
    fi
    if mountpoint -q -- "${state}" || mountpoint -q -- "${music}"; then
        echo "FAIL: ${state} or ${music} is a mountpoint; a mount cannot be renamed aside" >&2
        return 1
    fi
    if [[ ! -d "${parent}" ]]; then
        echo "FAIL: ${parent} does not exist; the library cannot be set aside" >&2
        return 1
    fi
    if [[ "$(stat -c %d -- "${music}")" != "$(stat -c %d -- "${parent}")" ]]; then
        echo "FAIL: ${music} and ${parent} are on different filesystems; the library would be copied, not renamed" >&2
        return 1
    fi
    return 0
}

# 0 when nothing at or under the path is mounted.
keep_music_no_mounts_under() {
    local path="$1" left
    left="$(findmnt -rno TARGET | awk -v p="${path}" '$0 == p || index($0, p "/") == 1' || true)"
    if [[ -n "${left}" ]]; then
        printf '%s\n' "${left}" >&2
        return 1
    fi
    return 0
}

# Record the hash, then rename the tree aside. The record is written
# first and renamed into place, so a tree never sits aside without one.
keep_music_set_aside() {
    local music="$1" aside="$2" pre="$3"
    keep_music_hash_usable "${pre}" || return 1
    [[ ! -e "${aside}/tree" ]] || return 1
    install -d -m 0700 "${aside}"
    printf '%s\n' "${pre}" > "${aside}/pre-hash.tmp"
    mv -f -- "${aside}/pre-hash.tmp" "${aside}/pre-hash"
    mv -T -- "${music}" "${aside}/tree"
    [[ ! -e "${music}" && -d "${aside}/tree" ]]
}

# Move what is under SRC into DST without overwriting anything. A file
# that exists on both sides, or a mount where a saved directory was
# that would have to receive files, is a failure. Never writes into a
# mount. Removes SRC directories it empties, and a saved directory that
# holds only empty directories where a mount now is (the old mountpoint).
keep_music_merge() {
    local src="$1" dst="$2" entry name rc=0
    while IFS= read -r -d '' entry; do
        name="${entry##*/}"
        if [[ ! -e "${dst}/${name}" && ! -L "${dst}/${name}" ]]; then
            mv -T -- "${entry}" "${dst}/${name}" || rc=1
        elif [[ -d "${entry}" && ! -L "${entry}" && -d "${dst}/${name}" && ! -L "${dst}/${name}" ]]; then
            if mountpoint -q -- "${dst}/${name}"; then
                if [[ -n "$(find "${entry}" -mindepth 1 ! -type d -print -quit 2>/dev/null)" ]]; then
                    echo "FAIL: ${dst}/${name} is a mount; the saved ${name}/ holds files and is left in place" >&2
                    rc=1
                else
                    # Only empty directories were saved here: the old
                    # mountpoint. Remove them; never a file.
                    find "${entry}" -depth -type d -empty -delete 2>/dev/null || rc=1
                fi
            else
                keep_music_merge "${entry}" "${dst}/${name}" || rc=1
            fi
        else
            echo "FAIL: ${dst}/${name} already exists; the saved copy is left in place" >&2
            rc=1
        fi
    done < <(find "${src}" -mindepth 1 -maxdepth 1 -print0)
    rmdir -- "${src}" 2>/dev/null || true
    return "${rc}"
}

keep_music_restore() {
    local music="$1" aside="$2"
    if [[ ! -d "${aside}/tree" ]]; then
        echo "FAIL: no set-aside library at ${aside}/tree" >&2
        return 1
    fi
    if [[ ! -e "${music}" && ! -L "${music}" ]]; then
        install -d -m 0755 "$(dirname "${music}")"
        mv -T -- "${aside}/tree" "${music}"
        return
    fi
    keep_music_merge "${aside}/tree" "${music}"
}

# Removes the aside record. Refuses while any saved file remains (rmdir
# on a non-empty tree fails); there is no recursive delete here.
keep_music_clear_aside() {
    local aside="$1"
    if [[ -e "${aside}/tree" ]]; then
        rmdir -- "${aside}/tree" || return 1
    fi
    rm -f -- "${aside}/pre-hash" "${aside}/pre-hash.tmp"
    rmdir -- "${aside}" 2>/dev/null || true
}

# Hash the library, then set it aside. Returns 1, with nothing moved,
# when no usable hash could be taken; 2 when the move failed.
keep_music_take_aside() {
    local music="$1" aside="$2"
    MUSIC_HASH_PRE="$(snapshot_music_hashes "${music}")"
    if ! keep_music_hash_usable "${MUSIC_HASH_PRE}"; then
        echo "FAIL: no hash of the music library was taken; nothing has been moved or removed" >&2
        return 1
    fi
    if ! keep_music_set_aside "${music}" "${aside}" "${MUSIC_HASH_PRE}"; then
        echo "FAIL: the library could not be set aside" >&2
        return 2
    fi
    KEEP_MUSIC_IS_ASIDE=1
    return 0
}

# Put the library back, hash it, and compare with MUSIC_HASH_PRE. Sets
# MUSIC_HASH_POST and MUSIC_HASH_PRESERVED. The aside record is removed
# only when the hashes are equal; otherwise the saved files stay.
keep_music_finish() {
    local music="$1" aside="$2"
    if keep_music_restore "${music}" "${aside}"; then
        echo "  library moved back"
    else
        echo "  FAILED to move the whole library back; what remains is at ${aside}/tree" >&2
    fi
    MUSIC_HASH_POST="$(snapshot_music_hashes "${music}")"
    if keep_music_hash_ok "${MUSIC_HASH_PRE:-}" "${MUSIC_HASH_POST}"; then
        MUSIC_HASH_PRESERVED="true"
        KEEP_MUSIC_IS_ASIDE=0
        if ! keep_music_clear_aside "${aside}"; then
            KEEP_MUSIC_RECORD_LEFT=1
            echo "  the library is back and its hash matches; the aside record at ${aside} could not be removed" >&2
        fi
        return 0
    fi
    MUSIC_HASH_PRESERVED="false"
    echo "FAIL: music library hash is missing or diverged" >&2
    echo "      pre  = ${MUSIC_HASH_PRE:-<none>}" >&2
    echo "      post = ${MUSIC_HASH_POST:-<none>}" >&2
    return 1
}

# The three dispatch hooks of the keep run. Each does nothing unless
# --keep-music was given, so the reinstall has one install path.
#
# Before anything else: is the library fit to be set aside, and is a
# library from an earlier run already aside.
keep_music_begin() {
    [[ "${KEEP_MUSIC}" == "1" ]] || return 0
    echo "  music library: can it be set aside, and is anything already aside ..."
    KEEP_MUSIC_STATE="$(keep_music_aside_state "${KEEP_MUSIC_DIR}" "${KEEP_MUSIC_ASIDE}")"
    case "${KEEP_MUSIC_STATE}" in
        conflict)
            echo "FAIL: ${KEEP_MUSIC_ASIDE} holds a library and ${KEEP_MUSIC_DIR} holds files, or the record is unreadable." >&2
            echo "      Nothing has been changed. Look at both, keep the one you want, remove the other, run again." >&2
            exit 1
            ;;
        resume)
            MUSIC_HASH_PRE="$(<"${KEEP_MUSIC_ASIDE}/pre-hash")"
            KEEP_MUSIC_IS_ASIDE=1
            echo "  resume: the library from an earlier run is set aside (sha256: ${MUSIC_HASH_PRE})"
            ;;
        *)
            keep_music_clear_aside "${KEEP_MUSIC_ASIDE}" || true
            keep_music_preflight_fresh "${KEEP_MUSIC_DIR}" "${KEEP_MUSIC_ASIDE}" || exit 1
            echo "  ok"
            ;;
    esac
}

# After the network work and before the wipe: stop what holds the
# library, unmount under /var/lib/evo, refuse if a mount remains, hash
# the library and move it aside.
keep_music_set_aside_step() {
    [[ "${KEEP_MUSIC}" == "1" ]] || return 0
    local take_rc=0
    stop_prior_steward
    systemctl stop mpd 2>/dev/null || true
    unmount_under_evo_state
    if ! keep_music_no_mounts_under /var/lib/evo; then
        echo "FAIL: the mounts above are still under /var/lib/evo; nothing has been moved or removed" >&2
        exit 4
    fi
    if [[ "${KEEP_MUSIC_STATE}" != "resume" ]]; then
        keep_music_take_aside "${KEEP_MUSIC_DIR}" "${KEEP_MUSIC_ASIDE}" || take_rc=$?
        # 1: no usable hash, nothing moved. 2: the move failed.
        if [[ "${take_rc}" -eq 1 ]]; then exit 1; elif [[ "${take_rc}" -ne 0 ]]; then exit 4; fi
    fi
    echo "  library hashed (sha256: ${MUSIC_HASH_PRE}) and set aside at ${KEEP_MUSIC_ASIDE}/tree"
}

# After the install: put the library back and require the hash to match.
# Without --keep-music the library went with the wipe, which the
# evidence record states.
keep_music_end_step() {
    if [[ "${KEEP_MUSIC}" != "1" ]]; then
        MUSIC_HASH_CHANGED="true"
        return 0
    fi
    echo "  putting the music library back, byte-equal to the hash taken before the move ..."
    if keep_music_finish "${KEEP_MUSIC_DIR}" "${KEEP_MUSIC_ASIDE}"; then
        echo "  ok (sha256: ${MUSIC_HASH_POST})"
        timeout 10 mpc update >/dev/null 2>&1 || true
    fi
}

# -------- Vanilla: configuration files of the installed packages --------
# `apt-get upgrade` with --force-confold, and a package reinstall with
# --force-confnew, both leave a modified configuration file of an
# unchanged package where it is. The packaged copy is taken from the
# package archive instead, before anything is removed, and put back
# after the wipe.
#
# The scope is every installed package, minus the skip lists below.
# Each skipped name or path is one whose packaged file would cut the
# operator off from the box or drop its address:
#   sudo          /etc/sudoers would be replaced under the operator.
#   openssh-server  the session running this command would be cut.
#   ifupdown      the host's network configuration stays as it is.
#   dhcpcd-base   /etc/dhcpcd.conf holds a static address.
# Paths: the boot loader and boot files (/boot, grub) are written by
# the boot piece of the same install on every run, and the hostname is
# not reset. network-manager is in scope: its connection profiles are
# not configuration files of the package and are not touched.
KEEP_CONF_SKIP_PACKAGES="sudo openssh-server ifupdown dhcpcd-base"
KEEP_CONF_SKIP_PATHS="/boot/* /etc/default/grub /etc/default/grub.d/* /etc/grub.d/* /etc/hostname /etc/hosts"

# 0 when the configuration file's path is on the skip list.
keep_conf_path_skipped() {
    local path="$1" pattern patterns
    # read -a splits without globbing: an unquoted expansion would
    # replace /boot/* with whatever is in /boot at the time.
    read -r -a patterns <<< "${KEEP_CONF_SKIP_PATHS}"
    for pattern in "${patterns[@]}"; do
        # shellcheck disable=SC2254
        case "${path}" in
            ${pattern}) return 0 ;;
        esac
    done
    return 1
}

# Every installed package, one per line (name:arch for a foreign arch).
installer_managed_packages() {
    dpkg-query -W -f='${db:Status-Status} ${binary:Package}\n' 2>/dev/null \
        | awk '$1 == "installed" { print $2 }' | sort -u
    return 0
}

# Paths of a package's configuration files that differ from the
# packaged copy, or are gone. dpkg records the packaged md5 of each.
modified_conffiles() {
    local pkg="$1" path md5 flag cur
    dpkg-query -W -f='${Conffiles}\n' "${pkg}" 2>/dev/null | while read -r path md5 flag; do
        [[ -n "${path}" && -n "${md5}" ]] || continue
        [[ "${flag:-}" != "obsolete" && "${md5}" != "newconffile" ]] || continue
        [[ ! -L "${path}" ]] || continue
        if [[ ! -e "${path}" ]]; then
            printf '%s\n' "${path}"
            continue
        fi
        cur="$(md5sum < "${path}" | awk '{print $1}')"
        if [[ "${cur}" != "${md5}" ]]; then
            printf '%s\n' "${path}"
        fi
    done
    return 0
}

# Extract the packaged copy of every modified configuration file of the
# installed packages into DEST (a tree rooted like /). Network and disk
# only; nothing on the host changes. A copy that cannot be had stops
# the run here, with the host untouched.
stage_packaged_conffiles() {
    local dest="$1" pkg version files path deb dl
    mkdir -p "${dest}"
    dl="${WORK_DIR}/conffile-debs"
    while IFS= read -r pkg; do
        [[ -n "${pkg}" ]] || continue
        case " ${KEEP_CONF_SKIP_PACKAGES} " in
            *" ${pkg%%:*} "*) continue ;;
        esac
        files=""
        while IFS= read -r path; do
            [[ -n "${path}" ]] || continue
            if keep_conf_path_skipped "${path}"; then continue; fi
            files+="${path}"$'\n'
        done < <(modified_conffiles "${pkg}")
        [[ -n "${files}" ]] || continue
        version="$(dpkg-query -W -f='${Version}' "${pkg}")"
        rm -rf "${dl}" ; mkdir -p "${dl}"
        if ! ( cd "${dl}" && apt-get -qq -o APT::Sandbox::User=root download "${pkg}=${version}" >/dev/null 2>&1 ) \
           && ! ( cd "${dl}" && apt-get -qq -o APT::Sandbox::User=root download "${pkg}" >/dev/null 2>&1 ); then
            echo "FAIL: could not download the packaged copy of ${pkg}; nothing has been removed" >&2
            return 1
        fi
        deb="$(find "${dl}" -maxdepth 1 -name '*.deb' -print -quit)"
        while IFS= read -r path; do
            [[ -n "${path}" ]] || continue
            if ! dpkg-deb --fsys-tarfile "${deb}" | tar -x -C "${dest}" -p --no-same-owner ".${path}" 2>/dev/null; then
                echo "FAIL: ${pkg} does not carry ${path}; nothing has been removed" >&2
                return 1
            fi
            echo "  packaged copy staged: ${path} (${pkg})"
        done <<< "${files}"
    done < <(installer_managed_packages)
    rm -rf "${dl}"
    return 0
}

# Put the staged packaged copies in place. DEST_PREFIX is empty on a
# host (the tree is rooted at /).
apply_packaged_conffiles() {
    local root="$1" prefix="${2:-}" f rel mode
    [[ -d "${root}" ]] || return 0
    while IFS= read -r -d '' f; do
        rel="${f#"${root}"}"
        mode="$(stat -c %a -- "${f}")"
        install -D -m "${mode}" -- "${f}" "${prefix}${rel}"
        echo "  packaged default restored: ${rel}"
    done < <(find "${root}" -type f -print0)
    return 0
}

# The network half of "return to vanilla". Upgrades the operating
# system, makes sure the installer's packages are present, and stages
# the packaged configuration. Nothing is removed. Runs before any
# removal so that a host that cannot reach its mirror is left as it was.
vanilla_prepare() {
    echo "  apt-get update ..."
    if ! DEBIAN_FRONTEND=noninteractive apt-get update -qq; then
        echo "FAIL: apt-get update did not succeed; nothing has been removed" >&2
        exit 2
    fi
    echo "  apt-get upgrade ..."
    if ! DEBIAN_FRONTEND=noninteractive apt-get -y -qq \
            -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold upgrade; then
        echo "FAIL: apt-get upgrade did not succeed; nothing has been removed" >&2
        exit 4
    fi
    echo "  staging packaged configuration files ..."
    if ! stage_packaged_conffiles "${WORK_DIR}/packaged-conffiles"; then
        exit 4
    fi
    # Everything that can refuse for want of a network, a mirror or a
    # package archive has run. From here the host changes.
    preflight_housekeeping
    ensure_system_packages
}

# -------- In-place upgrade (--mode=upgrade) --------
# The operating system and the player move forward; the state stays.
# Nothing here calls wipe_full, puts a packaged configuration file
# back, or touches the music library: the mode removes no directory
# under /var/lib/evo or /etc/evo, and /opt/evo is replaced by
# place_opt_evo, which is the same walk the other modes use.

# apt-get update and upgrade. The operator's modified configuration
# files stay: --force-confold keeps the installed copy when the package
# ships a new one. A refusal is before the host has changed anything the
# player owns, so the steward is still running when it exits.
upgrade_os_packages() {
    echo "  apt-get update ..."
    if ! DEBIAN_FRONTEND=noninteractive apt-get update -qq; then
        echo "FAIL: apt-get update did not succeed; the player has not been touched" >&2
        exit 2
    fi
    echo "  apt-get upgrade (the operator's configuration files are kept) ..."
    if ! DEBIAN_FRONTEND=noninteractive apt-get -y -qq \
            -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold upgrade; then
        echo "FAIL: apt-get upgrade did not succeed; the player has not been touched" >&2
        exit 4
    fi
}

# The UI. place_opt_evo copies the bundle's UI into a new release
# directory and over the top level of /opt/evo/ui, so a build that
# renamed or dropped a file would leave the old file beside the new
# ones. Before the copy, every entry of the top level goes except the
# four the runtime owns: data (its state), logs, releases and current.
# After it, releases older than the newest UPGRADE_UI_KEEP_RELEASES go;
# the one `current` points at is never removed. ROOT is empty on a host.
UPGRADE_UI_KEEP_RELEASES=2
upgrade_ui_clear_stale() {
    local ui="${1:-}/opt/evo/ui" entry
    [[ -d "${ui}" ]] || return 0
    for entry in "${ui}"/* "${ui}"/.[!.]*; do
        [[ -e "${entry}" || -L "${entry}" ]] || continue
        case "$(basename "${entry}")" in
            data|logs|releases|current) continue ;;
        esac
        rm -rf -- "${entry}"
    done
    return 0
}
upgrade_ui_prune_releases() {
    local ui="${1:-}/opt/evo/ui" cur rel n=0
    [[ -d "${ui}/releases" ]] || return 0
    cur="$(readlink -f "${ui}/current" 2>/dev/null || true)"
    while IFS= read -r rel; do
        n=$((n + 1))
        if (( n <= UPGRADE_UI_KEEP_RELEASES )); then continue; fi
        [[ "$(readlink -f "${rel}")" == "${cur}" ]] && continue
        rm -rf -- "${rel}"
    done < <(find "${ui}/releases" -mindepth 1 -maxdepth 1 -type d | sort -r)
    return 0
}

# Runs on every exit: names the aside library if the run ended while it
# was set aside, and removes the work dir.
installer_exit() {
    local rc=$?
    if [[ "${KEEP_MUSIC_IS_ASIDE}" == "1" ]]; then
        echo "" >&2
        echo "NOTE: the music library is set aside at ${KEEP_MUSIC_ASIDE}/tree." >&2
        echo "      It has not been deleted. Run the same command again to put it back." >&2
    elif [[ "${KEEP_MUSIC_RECORD_LEFT}" == "1" ]]; then
        echo "" >&2
        echo "NOTE: the music library is back and its hash matches." >&2
        echo "      The aside record at ${KEEP_MUSIC_ASIDE} could not be removed; look at it, then remove it." >&2
    fi
    if [[ -n "${WORK_DIR}" ]]; then
        rm -rf "${WORK_DIR}"
    fi
    return "${rc}"
}

# -------- Wipe primitives --------
restore_pre_evo_asound_conf() {
    # Restore the oldest pre-evo backup so the original
    # operator-set asound.conf survives the install round-trip.
    # Backups are named with a timestamp suffix (pre-evo.<YYYYmmddHHMMSS>),
    # so bash's default lexicographic glob order is chronological;
    # element 0 is the oldest.
    local oldest_backup=""
    shopt -s nullglob
    local backups=(/etc/asound.conf.pre-evo.*)
    shopt -u nullglob
    if (( ${#backups[@]} > 0 )); then
        oldest_backup="${backups[0]}"
    fi
    if [[ -n "${oldest_backup}" && -f "${oldest_backup}" ]]; then
        mv "${oldest_backup}" /etc/asound.conf
    else
        rm -f /etc/asound.conf
    fi
    # Clean up any remaining backups.
    shopt -s nullglob
    local remaining=(/etc/asound.conf.pre-evo.*)
    shopt -u nullglob
    if (( ${#remaining[@]} > 0 )); then
        rm -f "${remaining[@]}"
    fi
}

strip_evo_include_from_mpd_conf() {
    if [[ ! -f /etc/mpd.conf ]]; then
        return 0
    fi
    # Restore the pre-evo /etc/mpd.conf wholesale if a backup
    # from the original music_directory rewrite exists. The
    # backup is a single, fixed-name file created by
    # `sed -i.pre-evo-music`; restoring it reverses the
    # music_directory edit and any include lines added since.
    if [[ -f /etc/mpd.conf.pre-evo-music ]]; then
        mv /etc/mpd.conf.pre-evo-music /etc/mpd.conf
    fi
    # Even after the restore, additional include lines may
    # have been added by other paths (bootstrap.sh, earlier
    # evo-install.sh variants). Purge them too.
    purge_evo_mpd_includes
}

stop_prior_steward() {
    # Stop the whole operator surface before any wipe of
    # /opt/evo. evo-ui.service writes StandardOutput to
    # /opt/evo/ui/logs/runtime.log; if the unit stays enabled
    # while wipe_full removes that directory, systemd
    # restart-loops with status=209/STDOUT (hundreds of
    # failures per minute — the 2026-08-07 fleet incident).
    # Same class for evo-kiosk which depends on evo-ui.
    systemctl stop evo-kiosk 2>/dev/null || true
    systemctl stop evo-ui 2>/dev/null || true
    systemctl stop evo 2>/dev/null || true
    # Reset any auto-restart-pending state from a previously
    # broken unit (e.g. an earlier install attempt that left
    # the unit transitionally without ExecStart). Without
    # this, systemd keeps logging "Service has no ExecStart=,
    # ExecStop=, or SuccessAction=. Refusing." while it
    # auto-retries during the install transition.
    systemctl reset-failed evo evo-ui evo-kiosk 2>/dev/null || true
    # Kill any evo-device-audio process not under systemd's
    # control (manual sudo launches survive systemctl stop).
    pkill -KILL -f '/opt/evo/bin/evo-device-audio' 2>/dev/null || true
    pkill -KILL -f '/opt/evo/plugins/.*/plugin\.bin' 2>/dev/null || true
    pkill -KILL -f '/opt/evo/bin/evo-ui-runtime' 2>/dev/null || true
}

wipe_full() {
    stop_prior_steward
    # Unmount every mount under /var/lib/evo before rm -rf.
    # The network.shares plugin mounts remote CIFS/NFS shares at
    # /var/lib/evo/music/NAS/<alias>; those mounts are typically
    # read-only from the remote side so rm -rf on the mount
    # itself fails with EROFS and, under `set -e`, aborts the
    # whole wipe. Explicit umount-first is idempotent (no-op when
    # nothing is mounted) and closes the failure class before it
    # can strand the device between "old evo gone" and "new evo
    # not yet installed".
    unmount_under_evo_state
    rm -rf /opt/evo
    rm -rf /etc/evo
    rm -f /etc/sudoers.d/evo-* 2>/dev/null || true
    rm -f /etc/systemd/system/evo.service
    rm -rf /etc/systemd/system/evo.service.d
    # Companion units also own paths under /opt/evo and
    # /var/lib/evo. Drop them with the wipe so a half-applied
    # previous install cannot restart into a missing tree.
    rm -f /etc/systemd/system/evo-ui.service
    rm -rf /etc/systemd/system/evo-ui.service.d
    rm -f /etc/systemd/system/evo-kiosk.service
    rm -rf /etc/systemd/system/evo-kiosk.service.d
    systemctl disable evo-ui.service evo-kiosk.service 2>/dev/null || true
    rm -rf /var/lib/evo
    # The updater keeps its settings and trust under /etc/evo-updater
    # and its state under /var/lib/evo-updater: the chosen channel,
    # the record of what was applied, the last check and the history.
    # Neither is under /etc/evo or /var/lib/evo, so removing those two
    # alone leaves the updater as it was: the old history on the
    # Update page, the old channel, the old settings. A wipe takes
    # both; the placement step (install-updater.sh) writes the shipped
    # settings again and records the plugins of the fresh install.
    rm -rf /etc/evo-updater
    rm -rf /var/lib/evo-updater
    # Music destruction must clear MPD durable curation that
    # lives OUTSIDE /var/lib/evo. Otherwise favourites /
    # playlists / tag_cache / queue state survive p2 and the
    # UI shows ghost library rows (2026-08-08 Gone-parity gap).
    reset_mpd_curation_after_music_wipe
    restore_pre_evo_asound_conf
    strip_evo_include_from_mpd_conf
    systemctl daemon-reload
}

# Reset MPD state that references wiped local music.
# Idempotent. Leaves mpd stopped — bootstrap recreates the
# music triad then restarts mpd against a clean DB.
reset_mpd_curation_after_music_wipe() {
    systemctl stop mpd 2>/dev/null || true
    systemctl reset-failed mpd 2>/dev/null || true
    # Song index + player state.
    rm -f /var/lib/mpd/tag_cache \
          /var/lib/mpd/state \
          /var/lib/mpd/sticker.sql \
          /var/lib/mpd/sticker.sql-journal \
          /var/lib/mpd/sticker.sql-wal \
          /var/lib/mpd/sticker.sql-shm 2>/dev/null || true
    # Stored playlists including __favourites__.
    if [[ -d /var/lib/mpd/playlists ]]; then
        find /var/lib/mpd/playlists -mindepth 1 -maxdepth 1 \
            -exec rm -rf -- {} + 2>/dev/null || true
    fi
    echo "[wipe] reset /var/lib/mpd curation (tag_cache/state/stickers/playlists)"
}

# Unmount every mount whose target sits under /var/lib/evo,
# deepest first (so nested mounts unmount before their parents).
# Idempotent: no-op when /var/lib/evo has no mounts.
unmount_under_evo_state() {
    local mounts
    mounts="$(findmnt -rno TARGET | grep '^/var/lib/evo' || true)"
    if [[ -z "${mounts}" ]]; then
        return 0
    fi
    # Sort by path depth desc so children unmount before parents.
    while IFS= read -r mnt; do
        [[ -n "${mnt}" ]] || continue
        # umount -R handles nested mounts atomically per subtree.
        # Fall back to lazy unmount on EBUSY — the wipe is the
        # last thing this process does with the tree, so
        # deferred cleanup of open descriptors is acceptable.
        umount -R "${mnt}" 2>/dev/null \
            || umount -l "${mnt}" 2>/dev/null \
            || true
    done < <(printf '%s\n' "${mounts}" \
                 | awk '{ print length($0), $0 }' \
                 | sort -nr \
                 | awk '{ $1=""; sub(/^ /,""); print }')
}

wipe_config() {
    stop_prior_steward
    rm -rf /opt/evo
    rm -rf /etc/evo
    rm -f /etc/sudoers.d/evo-* 2>/dev/null || true
    rm -rf /etc/systemd/system/evo.service.d
    # Preserve /etc/systemd/system/evo.service (installer
    # re-applies it idempotently).
    # Wipe /var/lib/evo/* EXCEPT /var/lib/evo/music.
    if [[ -d /var/lib/evo ]]; then
        find /var/lib/evo -mindepth 1 -maxdepth 1 -not -name music -exec rm -rf -- {} +
    fi
    # The updater's settings and state, as in wipe_full.
    rm -rf /etc/evo-updater
    rm -rf /var/lib/evo-updater
    systemctl daemon-reload
}

wipe_user_data() {
    stop_prior_steward
    # Vacuum operator-generated state subdirs. Preserve
    # binaries, configs, sudoers, systemd, trust roots,
    # asound, mpd, music.
    rm -rf /var/lib/evo/state
    rm -rf /var/lib/evo/plugins
    rm -rf /var/lib/evo/https/credentials
    rm -rf /var/lib/evo/plans
    # The /etc/evo baseline re-application happens via
    # invoke_bootstrap_placement after the bundle is extracted.
    rm -rf /etc/evo
}

# -------- Apply (factored install stages) --------
place_opt_evo() {
    install -d -m 0755 -o root -g root /opt/evo /opt/evo/bin /opt/evo/plugins /opt/evo/catalogue
    install -m 0755 -o root -g root \
        "${STAGE_DIR}/bin/evo-device-audio" \
        /opt/evo/bin/evo-device-audio
    # UI shell + first-run setup overlay. The framework's HTTPS
    # substrate reads static assets from `EVO_HTTPS_STATIC_DIR`
    # (pinned to `/opt/evo/ui` by
    # `dist/systemd/evo.service.d/https.conf`). Without the SPA
    # here, the steward logs "EVO_HTTPS_STATIC_DIR points at a
    # path that does not exist or is not a directory;
    # static-asset serving disabled" and the operator UI is
    # unreachable at https://<device>:8443/. The bundle stages
    # the built SPA at `<bundle>/ui/`; install it verbatim to
    # the STATIC_DIR target.
    if [[ -d "${STAGE_DIR}/ui" ]]; then
        # UI SPA lands under a release-timestamped subdirectory,
        # then `current` becomes a symlink to it. The framework's
        # own HTTPS listener reads from `/opt/evo/ui` per
        # https.conf, so also stage a top-level copy for the
        # framework-side static-asset serving. evo-ui-runtime
        # (the operator-facing HTTP/HTTPS listener on 80/443)
        # resolves `active_release=/opt/evo/ui/current`.
        install -d -m 0755 -o root -g root /opt/evo/ui
        install -d -m 0755 -o "${SERVICE_USER}" -g "${SERVICE_USER}" \
            /opt/evo/ui/releases /opt/evo/ui/data /opt/evo/ui/logs
        local release_id
        release_id="$(date -u +%Y%m%dT%H%M%SZ)"
        local release_dir="/opt/evo/ui/releases/${release_id}"
        install -d -m 0755 -o "${SERVICE_USER}" -g "${SERVICE_USER}" \
            "${release_dir}"
        cp -a "${STAGE_DIR}/ui/." "${release_dir}/"
        # Point `current` at this release atomically. Idempotent
        # under repeated install runs — ln -sfn replaces an
        # existing symlink in place without leaving a stale dir.
        ln -sfn "${release_dir}" /opt/evo/ui/current
        # Top-level copy for the framework's `EVO_HTTPS_STATIC_DIR=/opt/evo/ui`
        # static-asset serving path. Both surfaces resolve to
        # the same content, from one bundled source.
        cp -a "${STAGE_DIR}/ui/." /opt/evo/ui/
        chown -R "${SERVICE_USER}:${SERVICE_USER}" /opt/evo/ui
    fi

    # evo-ui-runtime binary + evo-ui.service unit. The runtime
    # is what the operator's browser hits on ports 80/443; the
    # framework's own :8443 wire surface is what the runtime
    # reverse-proxies to. Without the binary, `evo-ui.service`
    # fail-loops with `status=209/STDOUT` and the operator UI
    # is unreachable on the default ports — the state seen on
    # the fleet before this composition landed.
    if [[ -x "${STAGE_DIR}/ui-runtime/evo-ui-runtime" ]]; then
        install -m 0755 -o root -g root \
            "${STAGE_DIR}/ui-runtime/evo-ui-runtime" \
            /opt/evo/bin/evo-ui-runtime
    fi
    if [[ -f "${STAGE_DIR}/ui-runtime/evo-ui.service.in" ]]; then
        # Guarantee the StandardOutput directory exists BEFORE
        # the unit is enabled. evo-ui.service fails with
        # status=209/STDOUT when /opt/evo/ui/logs is absent;
        # enable+daemon-reload can race a start if the unit
        # was previously WantedBy=multi-user.target.
        install -d -m 0755 -o "${SERVICE_USER}" -g "${SERVICE_USER}" \
            /opt/evo/ui /opt/evo/ui/logs /opt/evo/ui/data /opt/evo/ui/releases
        local unit_tmp
        unit_tmp="$(mktemp)"
        sed -e "s|@SERVICE_USER@|${SERVICE_USER}|g" \
            "${STAGE_DIR}/ui-runtime/evo-ui.service.in" > "${unit_tmp}"
        if grep -qE '@[A-Z_]+@' "${unit_tmp}"; then
            echo "FAIL: evo-ui.service unit still carries unresolved @TOKEN@ placeholders" >&2
            rm -f "${unit_tmp}"
            exit 4
        fi
        install -m 0644 -o root -g root "${unit_tmp}" \
            /etc/systemd/system/evo-ui.service
        rm -f "${unit_tmp}"
        systemctl daemon-reload
        systemctl enable evo-ui.service >/dev/null 2>&1 || true
    fi
    # Sweep stale plugin bundles + install fresh.
    local d p p_name
    for d in /opt/evo/plugins/*/; do
        if [[ -d "$d" ]]; then
            rm -rf "$d"
        fi
    done
    for p in "${STAGE_DIR}/plugins/"*/; do
        [[ -d "$p" ]] || continue
        p_name="$(basename "$p")"
        [[ -f "${p}/manifest.toml" ]] || continue
        install -d -m 0755 -o root -g root "/opt/evo/plugins/${p_name}"
        install -m 0644 -o root -g root "${p}/manifest.toml" "/opt/evo/plugins/${p_name}/manifest.toml"
        install -m 0644 -o root -g root "${p}/manifest.sig" "/opt/evo/plugins/${p_name}/manifest.sig"
        install -m 0755 -o root -g root "${p}/plugin.bin" "/opt/evo/plugins/${p_name}/plugin.bin"
        # Privileges contract — runtime admission engine reads
        # this file at /opt/evo/plugins/<id>/privileges.yaml.
        # Every functional plugin bundle MUST ship it; the
        # bundle-build step enforces presence on the stage side,
        # so the file is always present here.
        install -m 0644 -o root -g root "${p}/privileges.yaml" "/opt/evo/plugins/${p_name}/privileges.yaml"
        # Per-plugin data files (e.g. DAC catalogue source).
        if [[ -d "${p}/data" ]]; then
            install -d -m 0755 -o root -g root "/opt/evo/plugins/${p_name}/data"
            cp -a "${p}/data/." "/opt/evo/plugins/${p_name}/data/"
        fi
    done
    # Catalogue: compose schema_version preamble + fragment.
    local catalogue_path="/opt/evo/catalogue/default.toml"
    local tmp_cat
    tmp_cat="$(mktemp)"
    {
        echo "# Composed by evo-install.sh on $(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo "# Source fragment: dist/catalogue/audio-rack.toml"
        echo ""
        echo "schema_version = 1"
        echo ""
        cat "${STAGE_DIR}/dist/catalogue/audio-rack.toml"
    } > "${tmp_cat}"
    install -m 0644 -o root -g root "${tmp_cat}" "${catalogue_path}"
    rm -f "${tmp_cat}"
}

# A top-level `key = "value"` string from a bundle manifest, read
# before its first table. Prints nothing when the key is absent,
# empty, or not a plain string.
manifest_string() {
    local manifest="$1" key="$2"
    awk -v k="${key}" '
        /^\[/ { exit }
        $0 ~ "^" k " = \"[^\"\\\\]*\"$" {
            v = $0
            sub("^" k " = \"", "", v)
            sub("\"$", "", v)
            print v
            exit
        }
    ' "${manifest}"
}

# The installed release, which the system.info plugin reads: the
# staged manifest's `release`, `architecture` and `built_at_utc`,
# and nothing else. `version` is the Cargo version, not the
# release, and is not copied. A key the manifest lacks is left out
# of the record, never invented. Called once the staged binaries
# are in place and bootstrap has run, so the wipe is behind it and
# the file stays root-owned at 0644.
INSTALLED_RECORD="${INSTALLED_RECORD:-/var/lib/evo/installed.toml}"
write_installed_record() {
    local manifest="${1:-${STAGE_DIR}/bundle-manifest.toml}"
    local out="${2:-${INSTALLED_RECORD}}"
    local tmp key value
    mkdir -p "$(dirname "${out}")"
    tmp="$(mktemp "${out}.XXXXXX")"
    for key in release architecture built_at_utc; do
        value="$(manifest_string "${manifest}" "${key}")"
        if [[ -n "${value}" ]]; then
            printf '%s = "%s"\n' "${key}" "${value}" >> "${tmp}"
        fi
    done
    chmod 0644 "${tmp}"
    mv -f "${tmp}" "${out}"
    echo "  recorded the installed release in ${out}: $(manifest_string "${manifest}" release || true)"
}

install_main_systemd_unit() {
    # Main evo.service unit lives at /etc/systemd/system/evo.service.
    # bootstrap.sh handles only the .d/ drop-ins (exec-start.conf etc.);
    # the main unit is bundled with the steward and applied here so
    # bootstrap.sh's daemon-reload finds a complete unit + drop-in
    # pair. The framework reference unit (evo-core-eng) bakes
    # ExecStart=/opt/evo/bin/evo; the distribution drop-in
    # exec-start.conf clears that and substitutes
    # /opt/evo/bin/evo-device-audio.
    install -m 0644 -o root -g root \
        "${STAGE_DIR}/dist/systemd/evo.service" \
        /etc/systemd/system/evo.service
}

invoke_bootstrap_placement() {
    # Single canonical /etc placement primitive. bootstrap.sh
    # renders asound.conf with substituted card name, installs
    # sudoers drop-ins with the resolved service user, lays down
    # the .d/ drop-ins, plugins.d/ defaults (network probe_kind=off,
    # multiroom config), trust.d/ public keys, the operator ACL,
    # the MPD fragment + include injection, the modder directory,
    # the avahi disable, and runs its own verify section
    # (placeholder-residue check, amixer probe, aplay --dump-hw-params
    # probe). evo-install.sh's role is to FETCH + EXTRACT + INVOKE
    # bootstrap + add bundle-tier evidence on top — not to
    # reimplement placement in parallel.
    local bootstrap_path="${STAGE_DIR}/dist/scripts/bootstrap.sh"
    if [[ ! -f "${bootstrap_path}" ]]; then
        echo "FAIL: bundle missing dist/scripts/bootstrap.sh at ${bootstrap_path}" >&2
        exit 4
    fi
    local -a args=(--service-user "${SERVICE_USER}")
    if [[ -n "${EVO_INSTALL_AUDIO_CARD}" ]]; then
        args+=(--card "${EVO_INSTALL_AUDIO_CARD}")
    fi
    if [[ -n "${MULTIROOM_ROLE}" ]]; then
        args+=(--multiroom-role "${MULTIROOM_ROLE}")
    fi
    if [[ -n "${MULTIROOM_GROUP_ID}" ]]; then
        args+=(--multiroom-group-id "${MULTIROOM_GROUP_ID}")
    fi
    if [[ -n "${MULTIROOM_SOURCE_PCM}" ]]; then
        args+=(--multiroom-source-pcm "${MULTIROOM_SOURCE_PCM}")
    fi
    if [[ -n "${MULTIROOM_ALSA_PCM}" ]]; then
        args+=(--multiroom-alsa-pcm "${MULTIROOM_ALSA_PCM}")
    fi
    if [[ -n "${MULTIROOM_GROUP_MEMBERS}" ]]; then
        args+=(--multiroom-group-members "${MULTIROOM_GROUP_MEMBERS}")
    fi
    if [[ -n "${MULTIROOM_GROUP_MEMBER_ADDRESSES}" ]]; then
        args+=(--multiroom-group-member-addresses "${MULTIROOM_GROUP_MEMBER_ADDRESSES}")
    fi
    # EVO_DIST_DIR points bootstrap.sh at the bundle-staged tree
    # instead of its own script-relative dist/ parent.
    # bootstrap.sh exits 2 on placeholder-residue, visudo
    # failure, or no detectable playback card; the install
    # primitive surfaces that to the operator.
    local rc=0
    EVO_DIST_DIR="${STAGE_DIR}/dist" bash "${bootstrap_path}" "${args[@]}" \
        || rc=$?
    if (( rc != 0 )); then
        # install_main_systemd_unit ran immediately before this
        # and placed the framework reference unit, which carries
        # no concrete ExecStart on purpose — the distribution's
        # exec-start.conf drop-in supplies it. bootstrap.sh
        # writes that drop-in, so an abort before it leaves a
        # unit systemd refuses to load, and every later
        # `systemctl` on the box reports bad-setting instead of
        # the real reason the install stopped.
        #
        # Take the half-placed unit back out. The decision is
        # in lib/ so the regression suite can drive it against a
        # temp root; see that file for why the drop-in is the
        # discriminator.
        # shellcheck source=lib/unwind-half-placed-unit.sh
        . "${STAGE_DIR}/dist/scripts/lib/unwind-half-placed-unit.sh"
        if unwind_half_placed_unit ""; then
            systemctl daemon-reload || true
            echo "  removed half-placed evo.service (no ExecStart drop-in;" >&2
            echo "  leaving it would report bad-setting instead of this error)" >&2
        fi
        return "$rc"
    fi
}

# evo-plugin-tool, the operator CLI, from the signed 0.1.13.0 slot
# on the artefacts plane. The URL is pinned to the plane commit
# that published the slot, so a later push to the plane cannot
# change what an install places.
#
# The binary, its .sha256 and its .sig are fetched to a temp dir.
# The hash is checked first, then the signature against the
# commons plugin key that bootstrap placed in /etc/evo/trust.d/.
# Only a binary that passes both is installed, under a temporary
# name in /opt/evo/bin that is then renamed into place, so the
# path is the earlier file or the verified one and never part of
# either. A missing file, a missing key, a bad hash or a bad
# signature returns non-zero, places nothing, and leaves no temp
# file.
#
# The function uses nothing else from this script:
# deploy-distribution.sh ships its text to the target and runs it
# there as root. The optional arguments, a root prefix and a slot
# base URL, are for the regression test.
place_plugin_tool() {
    local root="${1:-}"
    local base="${2:-https://raw.githubusercontent.com/foonerd/evo-device-audio-artefacts/751d275/binaries/evo-plugin-tool/0.1.13.0}"
    local key="${root}/etc/evo/trust.d/commons-plugin-signing-public.pem"
    local bin_dir="${root}/opt/evo/bin"
    local triple tool name tmp want have staged
    case "$(uname -m)" in
        x86_64)  triple="x86_64-unknown-linux-gnu" ;;
        aarch64) triple="aarch64-unknown-linux-gnu" ;;
        armv7l)  triple="armv7-unknown-linux-gnueabihf" ;;
        *)
            echo "FAIL: no evo-plugin-tool for architecture $(uname -m)" >&2
            return 1
            ;;
    esac
    for tool in curl sha256sum openssl awk install mktemp mv; do
        if ! command -v "${tool}" >/dev/null 2>&1; then
            echo "FAIL: required tool missing: ${tool}" >&2
            return 1
        fi
    done
    if [[ ! -f "${key}" ]]; then
        echo "FAIL: commons plugin key missing at ${key}; evo-plugin-tool not placed" >&2
        return 4
    fi
    if ! tmp="$(mktemp -d)"; then
        echo "FAIL: could not create a temp dir for evo-plugin-tool" >&2
        return 4
    fi
    for name in evo-plugin-tool evo-plugin-tool.sha256 evo-plugin-tool.sig; do
        if ! curl -fsSL --connect-timeout 10 --max-time 300 \
                -o "${tmp}/${name}" "${base}/${triple}/${name}"; then
            echo "FAIL: fetch ${base}/${triple}/${name} failed" >&2
            rm -rf "${tmp}"
            return 2
        fi
    done
    want="$(awk 'NR == 1 { print $1 }' "${tmp}/evo-plugin-tool.sha256")" || want=""
    have="$(sha256sum "${tmp}/evo-plugin-tool" | awk '{ print $1 }')" || have=""
    if [[ ! "${want}" =~ ^[0-9a-f]{64}$ || "${have}" != "${want}" ]]; then
        echo "FAIL: evo-plugin-tool sha256 is ${have:-unreadable}; its .sha256 says ${want:-nothing}" >&2
        rm -rf "${tmp}"
        return 3
    fi
    if ! openssl pkeyutl -verify -pubin -inkey "${key}" \
            -rawin -in "${tmp}/evo-plugin-tool" \
            -sigfile "${tmp}/evo-plugin-tool.sig" >/dev/null 2>&1; then
        echo "FAIL: evo-plugin-tool signature does not verify against ${key}" >&2
        rm -rf "${tmp}"
        return 3
    fi
    # A staged copy left by a run that was killed before its
    # rename.
    rm -f "${bin_dir}"/.evo-plugin-tool.*
    if ! staged="$(mktemp "${bin_dir}/.evo-plugin-tool.XXXXXX")"; then
        echo "FAIL: could not stage evo-plugin-tool in ${bin_dir}" >&2
        rm -rf "${tmp}"
        return 4
    fi
    if ! install -m 0755 -o root -g root "${tmp}/evo-plugin-tool" "${staged}" \
            || ! mv -f "${staged}" "${bin_dir}/evo-plugin-tool"; then
        echo "FAIL: could not place ${bin_dir}/evo-plugin-tool" >&2
        rm -f "${staged}"
        rm -rf "${tmp}"
        return 4
    fi
    rm -rf "${tmp}"
    echo "  placed ${bin_dir}/evo-plugin-tool from ${base}/${triple} (sha256 ${have})"
}

purge_evo_mpd_includes() {
    # Strip ALL evo-related markers from /etc/mpd.conf so the
    # next inject lands on a clean baseline. Idempotent.
    # Targets:
    #   1. Lines `include "/etc/evo/mpd.conf"` (any whitespace).
    #   2. Lines `include_optional "/etc/evo/mpd.conf"` (any whitespace).
    #   3. Delimited block:
    #        # >>> evo-device-audio (...) — DO NOT EDIT >>>
    #        ...
    #        # <<< evo-device-audio (...) — DO NOT EDIT <<<
    #      Earlier bootstrap.sh and earlier evo-install.sh
    #      versions both wrap their canonical include in this
    #      block. Match by the `evo-device-audio` keyword in
    #      the start marker so future variants are caught.
    if [[ ! -f /etc/mpd.conf ]]; then
        return 0
    fi
    sed -i.pre-evo-purge \
        -e '/^[[:space:]]*include[[:space:]]\+"\/etc\/evo\/mpd\.conf"[[:space:]]*$/d' \
        -e '/^[[:space:]]*include_optional[[:space:]]\+"\/etc\/evo\/mpd\.conf"[[:space:]]*$/d' \
        -e '/^[[:space:]]*#[[:space:]]*>>>[[:space:]]*evo-device-audio.*>>>[[:space:]]*$/,/^[[:space:]]*#[[:space:]]*<<<[[:space:]]*evo-device-audio.*<<<[[:space:]]*$/d' \
        /etc/mpd.conf
    # Drop trailing blank lines left behind by the deletes.
    sed -i -e ':a' -e '/^$/{$d;N;ba' -e '}' /etc/mpd.conf
}

unit_exists() {
    systemctl cat "$1" >/dev/null 2>&1
}

wait_for_local_shell() {
    # evo-ui binds :80/:443. The kiosk unit's ExecStartPre
    # waits on this URL; starting kiosk before the shell
    # answers leaves glass on a connection-refused page.
    local deadline code
    deadline=$(( $(date +%s) + 30 ))
    while [[ $(date +%s) -lt ${deadline} ]]; do
        code="$(curl -sS -o /dev/null -w '%{http_code}' \
            --connect-timeout 1 http://127.0.0.1/ 2>/dev/null || true)"
        if [[ "${code}" =~ ^[23][0-9][0-9]$ ]]; then
            return 0
        fi
        code="$(curl -skS -o /dev/null -w '%{http_code}' \
            --connect-timeout 1 https://127.0.0.1/ 2>/dev/null || true)"
        if [[ "${code}" =~ ^[23][0-9][0-9]$ ]]; then
            return 0
        fi
        sleep 1
    done
    return 1
}

STEWARD_INVOCATION_ID=""
start_steward() {
    systemctl daemon-reload
    systemctl enable evo.service >/dev/null 2>&1 || true
    systemctl restart evo.service
    # The admission verdict reads this invocation's journal and no other.
    STEWARD_INVOCATION_ID="$(systemctl show evo.service -p InvocationID --value 2>/dev/null || true)"
}

# stop_prior_steward stops evo-ui and evo-kiosk so a wipe
# cannot 209/STDOUT-loop on a missing log dir. The other
# half: after step 7 has placed the units and trees, start
# them again in dependency order. Without this, wipe-config
# reports rc=0 and hands back a box with no browser and no
# glass — both units stay enabled, so only a reboot hid it.
start_operator_surface() {
    start_steward
    if unit_exists evo-ui.service; then
        systemctl enable evo-ui.service >/dev/null 2>&1 || true
        systemctl restart evo-ui.service
        echo "  started evo-ui.service"
        if ! wait_for_local_shell; then
            echo "  WARN: evo-ui started but http://127.0.0.1/ did not answer yet" >&2
        fi
    else
        echo "  evo-ui.service absent — no browser session to start"
    fi
    if unit_exists evo-kiosk.service; then
        systemctl enable evo-kiosk.service >/dev/null 2>&1 || true
        systemctl restart evo-kiosk.service
        echo "  started evo-kiosk.service"
    else
        echo "  evo-kiosk.service absent — no glass session to start"
    fi
}

# -------- Post-condition verification --------
ACTIVE_STATE=""
PLUGINS_ADMITTED=0
PLUGINS_EXPECTED=0
ADMISSION_FAILURES=0
# Not measured. The framework reports an undeclared subject at a log
# level the installer's journal read cannot see, so the old count of
# zero was a blind zero. Reported as `unmeasured`, never as 0.
NOT_DECLARED="unmeasured"
CATALOGUE_SOURCE=""

JOURNAL_FAIL_HITS=""
JOURNAL_FAIL_COUNT=0
# Operator surface. wipe-config used to leave these stopped
# and still exit 0. Values: ok / inactive / absent (units)
# and ok / refused / skipped (shell fetch).
EVO_UI_CHECK="not_run"
EVO_KIOSK_CHECK="not_run"
SHELL_FETCH="not_run"
# Active PCM playback probe state. Set by verify_pcm_playback().
# Values: not_run / ok / busy / fail / skipped_no_aplay /
# skipped_no_probe_wav. No value gates POST_OK — the probe is
# evidence, not a verdict on the install. `busy` means the chain
# works and MPD already holds the device; `fail` means the card
# written into asound.conf will not open for playback right
# now, which is an audio-output problem the operator resolves by
# choosing their listening device, not a reason to leave them
# without a running system to choose it on.
PCM_PLAYBACK_PROBE="not_run"

# Count functional plugin bundles staged in the extracted
# bundle (directories under plugins/ that carry a
# manifest.toml). Dist-only template trees (sudoers wrappers
# without a wire binary) are excluded. This is the post-
# condition bar for "reinstall recreated the full operator
# surface" — a subset bundle must hard-fail, not greenwash.
count_expected_plugins_from_stage() {
    local p count=0
    [[ -d "${STAGE_DIR}/plugins" ]] || { echo 0; return; }
    for p in "${STAGE_DIR}/plugins/"*/; do
        [[ -f "${p}/manifest.toml" ]] || continue
        [[ -f "${p}/plugin.bin" ]] || continue
        count=$((count + 1))
    done
    echo "${count}"
}

# mpd journal lines that are real install defects.
#
# Reads mpd journal text on stdin, writes the offending lines on
# stdout. Empty output means nothing in mpd's journal is an
# install failure. The count of those lines is what the
# post-condition gate fails on.
#
# NAMED DEFECTS, not "anything saying fail". This predicate used
# to be the inverse: match any line containing `fail`, then
# subtract a whitelist of two known-benign first-boot lines. That
# shape was wrong in both directions.
#
#   False FAIL. `exception: Failed to open audio output` matched.
#   Whether audio opened already has exactly one owner —
#   verify_pcm_playback, which records it as evidence and
#   deliberately does not fail the install, because the listening
#   device is chosen in Settings -> System -> Audio and an
#   HDMI-only or Pulse-held host is installed correctly. Two
#   evaluators, one fact, opposite verdicts: a live VM
#   wipe-config on 2026-09-11 came out pcm.evo=ok, 19/19
#   admitted, music hash preserved, all services active, and
#   exited 5 on that single line — sending an operator toward
#   --mode=reinstall on a machine that was fine.
#
#   False PASS. The comment above the old predicate claimed
#   `Database corrupted` and `Config error` still counted. Read
#   them: neither string contains `fail`. They never matched, so
#   two of the four named defects were invisible to the gate the
#   whole time.
#
# So the predicate names what a defect IS. Adding a defect means
# adding it here, deliberately; it does not mean widening a
# whitelist until the gate means nothing.
#
# TOKENS COME FROM THE BINARY, NOT FROM PROSE. Every string
# below was read out of `strings /usr/bin/mpd` on a 0.24.4 host.
# The first version of this predicate was filled from the comment
# that preceded it, which named `Bind failed` and `Config error`.
# Neither is in the binary. MPD cannot emit them, so a genuine
# bind failure — which the retired fail(ed|ure)? scan WOULD have
# caught — sailed through as a PASS. A false PASS hides a broken
# install; it is the worse half of the same bug.
#
#   Database corrupted                - database unusable
#   exception: Failed to bind socket  - could not take the socket
#   exception: Failed to bind to '<addr>'
#                                     - could not take the address
#   unrecognized parameter: <name>    - mpd.conf has a bad setting
#   Error in <file> line <n>          - mpd.conf failed to parse
#   configuration file does not exist: /etc/mpd.conf
#                                     - the distribution's config
#                                       pin is absent
#   Failed to listen on socket        - no socket to serve on
#   Failed to listen on *:<port>      - no TCP port to serve on
#   Failed to listen on <addr> (line <n>)
#                                     - a configured listener
#                                       address could not be taken
#   Failed to open "/var/lib/evo/music"
#                                     - the library path the
#                          distribution pins did not open. Keyed
#                          on the PATH, not the phrase: mpd words
#                          a missing music directory exactly as it
#                          words the absent tag_cache/state files
#                          on first boot, which are normal.
#
# Deliberately NOT counted, and present in the same binary:
#
#   bind to '<a>' failed (continuing anyway, because binding to
#   '<b>' succeeded)          - mpd bound elsewhere and runs
#   Failed to listen on <x> (not fatal)
#                             - mpd says so itself
#   Default TCP listener setup failed, but this is okay because
#   we have a $XDG_RUNTIME_DIR listener
#                             - mpd says so itself
#
# THE TOKEN IS THE OUTER FACT, NOT THE INNER THROW. MPD composes
# benign lines that quote a fatal-sounding exception inside them:
#
#   bind to '<a>' failed (continuing anyway, because binding to
#   '<b>' succeeded): Failed to bind socket: Address already in use
#   Decoder plugin "wildmidi" is unavailable: configuration file
#   does not exist: /etc/timidity/timidity.cfg
#   Input plugin "<x>" is unavailable: <same shape>
#
# The first is the ordinary dual-stack case on Linux with
# bindv6only=0 — MPD bound v4, could not also bind v6, says so,
# and serves. The second is an optional decoder declining because
# ITS OWN config is missing; nothing about evo is wrong. A bare
# `Failed to bind socket` or `configuration file does not exist:`
# matches inside both, so the naive tokens turned two normal
# startup lines into a failed install.
#
# So: the bind tokens are anchored to `exception: `, which is how
# MPD prefixes the line's OWN uncaught exception — inside a
# composed line the throw is preceded by `): `, not by
# `exception: `. And the config token is keyed to the path the
# distribution pins, /etc/mpd.conf, so another component's config
# cannot answer for ours. Neither is a subtraction.
#
# Residual, stated rather than hidden: anchoring on `exception: `
# means a fatal bind logged WITHOUT that prefix would not count.
# Every fatal form observed on 0.24.4 carries it, and the
# alternative — matching the bare token and subtracting the
# composed lines — is the whitelist shape this function exists to
# avoid.
#
# The listen family is why this is an allowlist of SHAPES rather
# than of prefixes. `Failed to listen on` alone matches the fatal
# three AND the benign one, which would force a subtraction — a
# whitelist wearing a different hat, and the exact shape retired
# from this function. Each fatal listen shape is named tightly
# enough that the `(not fatal)` line cannot satisfy any of them:
# the literal `socket`, the literal `*:`, and a trailing
# `(line <n>)` are all absent from it.
#
# Matching is case-sensitive: these are fixed strings in the
# binary, and exactness is what keeps the two non-fatal
# neighbours above out.
#
# Extracted so the test suite evaluates THIS function rather than
# a copy of the predicate — dist/scripts/tests/mpd-journal-classifier.test.sh
# pulls it out of this shipped file.
mpd_journal_defects() {
    grep -E \
        -e 'Database corrupted' \
        -e 'exception: Failed to bind socket' \
        -e "exception: Failed to bind to '" \
        -e 'unrecognized parameter:' \
        -e 'Error in .+ line [0-9]' \
        -e 'configuration file does not exist: /etc/mpd\.conf' \
        -e 'Failed to listen on socket' \
        -e 'Failed to listen on \*:' \
        -e 'Failed to listen on .+ \(line [0-9]+\)' \
        -e 'Failed to open "/var/lib/evo/music"' \
        || true
}

# The steward's journal lines that fail an install: every line with
# the word fail, failed or failure, plus the one line that says a
# retried job gave up without using that word.
#
# Two lines of the artwork hash pass (playback.mpd, artwork_hash.rs)
# are the reason this is a function and not an inline grep:
#
#   WARN artwork hash pass abandoned: the local art tier did not
#        answer; will retry attempt=0 failed=5
#   WARN artwork hash pass gave up after its retries; rows without
#        a hash fall back to artwork_url until the next scan
#
# The first is the notice of an attempt that the plugin retries on
# its own (15 s, 60 s, 180 s). At a plugin load the art tier is
# often not up yet, so it appears once per steward start on a
# healthy box; its `failed=<n>` is a structured field, not a defect.
# Counting it failed the first install of v0.1.13.6 on a box that was
# serving. The second is the verdict: every retry was used and the
# pass did not settle. It carries no `fail` word, so the word match
# alone never saw it.
#
# So: the retry notice, matched by its whole message so that no other
# line with `failed=` in it can hide behind it, is the one line taken
# out; the give-up line is named and counted. Nothing else is
# subtracted. `mpd listallinfo failed` and every other line that says
# failed keep failing the install, as before.
#
# Residual, stated rather than hidden: the give-up line is written
# about 255 s after the first attempt, and the post-condition reads a
# 60 s window. A live install sees the give-up line only if the
# window is wider than that; this function counts it whenever it is
# given it.
#
# Extracted so the test suite evaluates THIS function rather than a
# copy of the predicate — dist/scripts/tests/installer-journal-scan.test.sh
# pulls it out of this shipped file.
steward_journal_defects() {
    grep -iE \
        -e 'fail(ed|ure)?\b' \
        -e 'artwork hash pass gave up after its retries' \
        | grep -vF \
            -e 'artwork hash pass abandoned: the local art tier did not answer; will retry' \
        || true
}

# Names of the plugins the extracted bundle ships, as
# count_expected_plugins_from_stage counts them.
expected_plugin_names_from_stage() {
    local p
    [[ -d "${STAGE_DIR}/plugins" ]] || return 0
    for p in "${STAGE_DIR}/plugins/"*/; do
        [[ -f "${p}manifest.toml" && -f "${p}plugin.bin" ]] || continue
        basename "${p}"
    done
}

# Admission, by the shipped verdict. Reads the journal of this steward
# invocation (not a time window) and the plugin sockets, and judges
# each plugin the bundle shipped. plugin_admission_verdict is the same
# function deploy-distribution.sh uses, taken from the bundle.
#
# Sets ADMISSION_FAILURES to the number of plugins it fails, and prints
# one line per plugin. An invocation the installer cannot identify is a
# failure, not a zero: the journal cannot be scoped, so nothing was
# measured.
verify_plugin_admission() {
    local lib="${STAGE_DIR}/dist/scripts/lib/plugin-admission-verdict.sh"
    local -a shipped=()
    local name journal admitted verdict
    while IFS= read -r name; do
        [[ -n "${name}" ]] && shipped+=("${name}")
    done < <(expected_plugin_names_from_stage)
    ADMISSION_FAILURES=0
    if [[ ! -f "${lib}" ]]; then
        echo "  [FAIL] admission verdict unavailable: bundle has no dist/scripts/lib/plugin-admission-verdict.sh" >&2
        ADMISSION_FAILURES=$(( ${#shipped[@]} > 0 ? ${#shipped[@]} : 1 ))
        return 0
    fi
    if [[ -z "${STEWARD_INVOCATION_ID}" ]]; then
        echo "  [FAIL] admission verdict unavailable: systemd reported no InvocationID for evo.service" >&2
        ADMISSION_FAILURES=$(( ${#shipped[@]} > 0 ? ${#shipped[@]} : 1 ))
        return 0
    fi
    # shellcheck source=lib/plugin-admission-verdict.sh
    source "${lib}"
    journal="$(journalctl -u evo.service "_SYSTEMD_INVOCATION_ID=${STEWARD_INVOCATION_ID}" \
        --no-pager -o cat 2>/dev/null || true)"
    admitted="$(find "${EVO_PLUGINS_RUN_DIR:-/run/evo/plugins}" -maxdepth 1 -name '*.sock' -printf '%f\n' 2>/dev/null \
        | sed 's/\.sock$//' || true)"
    verdict="$(plugin_admission_verdict "${journal}" "${admitted}" "${shipped[@]}" || true)"
    ADMISSION_FAILURES="$(grep -c '^  \[FAIL\]' <<<"${verdict}" || true)"
    if [[ "${ADMISSION_FAILURES}" -gt 0 ]]; then
        grep '^  \[FAIL\]' <<<"${verdict}" >&2
    fi
}

# Catalogue source, from the steward itself: describe_capabilities on
# its client socket, asked as the user running the installer (root).
# The install fails unless the answer is `configured`. The steward
# starts from a malformed catalogue on its last-known-good shadow or on
# the built-in skeleton and says so only here and in a warn line the
# default log level can hide, so the journal is not a witness.
#
# If the socket cannot be read, the install stops and prints the error.
# There is no fallback to the journal. The socket takes a moment to
# appear after the unit starts, so a refused connection is retried
# until EVO_INSTALL_SOCKET_WAIT_SECS (default 30) has passed.
read_catalogue_source() {
    local tool="${EVO_PLUGIN_TOOL_BIN:-/opt/evo/bin/evo-plugin-tool}"
    local sock="${EVO_STEWARD_SOCKET:-/run/evo/evo.sock}"
    local wait_secs="${EVO_INSTALL_SOCKET_WAIT_SECS:-30}"
    local deadline out="" rc=1
    CATALOGUE_SOURCE=""
    deadline=$(( $(date +%s) + wait_secs ))
    while :; do
        if [[ ! -x "${tool}" ]]; then
            out="evo-plugin-tool is not installed at ${tool}"
            rc=127
        else
            rc=0
            out="$("${tool}" admin describe-capabilities --socket "${sock}" 2>&1)" || rc=$?
        fi
        [[ "${rc}" -eq 0 ]] && break
        [[ "$(date +%s)" -ge "${deadline}" ]] && break
        sleep 1
    done
    if [[ "${rc}" -ne 0 ]]; then
        echo "FAIL: describe_capabilities on ${sock} as $(id -un) failed (rc=${rc}):" >&2
        printf '%s\n' "${out}" | sed 's/^/      /' >&2
        echo "      the catalogue source is read from the steward and nowhere else; stopping" >&2
        exit 5
    fi
    CATALOGUE_SOURCE="$(awk '$1 == "catalogue_source:" { print $2; exit }' <<<"${out}")"
    CATALOGUE_SOURCE="${CATALOGUE_SOURCE:-unknown}"
}

verify_post_condition() {
    local deadline
    deadline=$(( $(date +%s) + 60 ))
    # Wait for evo.service to become active. This is the systemd
    # start-up gate — plugin admission (which we poll below)
    # starts only after this succeeds.
    while [[ $(date +%s) -lt ${deadline} ]]; do
        if systemctl is-active evo >/dev/null 2>&1; then
            break
        fi
        sleep 1
    done
    ACTIVE_STATE="$(systemctl is-active evo 2>/dev/null || echo unknown)"
    PLUGINS_EXPECTED="$(count_expected_plugins_from_stage)"

    # Poll-until-stable admitted-plugin count. Prior shape was
    # a single snapshot after a fixed 3-second sleep, which
    # under-counted on slower rigs whose OOP plugin population
    # was still admitting in sequence (Debian-minimal x86_64
    # hosts consistently produced 11/19 or 13/19 snapshots
    # where live post-settle was 19/19). The install then
    # reported failure on a race condition, not a real defect.
    #
    # Stop conditions:
    #   * reached PLUGINS_EXPECTED (short-circuit: done),
    #   * or same count for 6 consecutive samples (~3s stable
    #     window: admission has quiesced below the expected
    #     count, real defect worth surfacing),
    #   * or hit poll deadline (report what we saw).
    #
    # Count admitted plugins by listing the per-plugin Unix
    # sockets the steward creates under /var/run/evo/plugins/.
    # Each successfully-admitted OOP plugin exposes its
    # request-socket here; this is observable substrate
    # independent of the steward's log-level filter (default
    # RUST_LOG=warn hides INFO-level "plugin admitted" lines).
    local stable_count=0 last_count=-1 poll_deadline
    poll_deadline=$(( $(date +%s) + 60 ))
    while [[ $(date +%s) -lt ${poll_deadline} ]]; do
        if [[ -d /var/run/evo/plugins ]]; then
            PLUGINS_ADMITTED=$(find /var/run/evo/plugins -maxdepth 1 -name '*.sock' 2>/dev/null | wc -l)
        else
            PLUGINS_ADMITTED=0
        fi
        if [[ "${PLUGINS_ADMITTED}" -ge "${PLUGINS_EXPECTED}" ]]; then
            break
        fi
        if [[ "${PLUGINS_ADMITTED}" -eq "${last_count}" ]]; then
            stable_count=$(( stable_count + 1 ))
            if [[ "${stable_count}" -ge 6 ]]; then
                break
            fi
        else
            stable_count=0
            last_count="${PLUGINS_ADMITTED}"
        fi
        sleep 0.5
    done
    verify_plugin_admission
    NOT_DECLARED="unmeasured"
    read_catalogue_source

    verify_pcm_playback
    verify_smb_netbios_matches_hostname
    verify_lan_discovery_daemons_up
    verify_storage_usb_provisioning
    verify_operator_surface
}

# The steward and mpd journals, read once, after every other check.
#
# This is the last check before the verdict, in every mode: it runs
# after verify_post_condition and after the music-library comparison,
# and before the evidence, the count on screen and the banner. The
# steward keeps writing for some seconds after it has admitted its
# plugins (a plugin's first discovery sweep logs when its own deadline
# ends), and the checks above take seconds of their own. A read taken
# straight after admission cannot see a line written in that gap, and
# the install then printed a count the journal already contradicted.
# Same predicates, same 60-second lookback; nothing here waits.
verify_steward_journal() {
    # Two journals, two owners.
    #
    # evo: any line matching fail(ed|ure)? is an install failure,
    # and so is the artwork pass's give-up line. The steward is
    # ours; it does not log that word in normal operation, so the
    # strict scan is honest there. The one exception is the artwork
    # pass's own retry notice, which carries a `failed=<n>` field
    # and is not a defect; steward_journal_defects says why.
    #
    # mpd: NOT the same rule. mpd is a third-party daemon whose
    # normal first boot says `fail` about things that are not
    # failures, and whose real defects mostly do not say it at
    # all. `mpd_journal_defects` names the fatal strings instead;
    # see the comment on that function for why each one is there
    # and where it was read from.
    #
    # Whether audio opened is NOT decided here. That fact has one
    # owner — verify_pcm_playback — which records it as
    # evidence and does not fail the install, because the
    # listening device is chosen in Settings -> System -> Audio.
    local fail_evo fail_mpd
    fail_evo=$(journalctl -u evo --since "60 seconds ago" --no-pager 2>/dev/null \
        | steward_journal_defects)
    fail_mpd=$(journalctl -u mpd --since "60 seconds ago" --no-pager 2>/dev/null \
        | mpd_journal_defects)
    JOURNAL_FAIL_HITS="${fail_evo}"
    if [[ -n "${fail_mpd}" ]]; then
        JOURNAL_FAIL_HITS="${JOURNAL_FAIL_HITS}${JOURNAL_FAIL_HITS:+$'\n'}${fail_mpd}"
    fi
    if [[ -n "${JOURNAL_FAIL_HITS}" ]]; then
        JOURNAL_FAIL_COUNT=$(printf '%s\n' "${JOURNAL_FAIL_HITS}" | grep -c . || true)
    else
        JOURNAL_FAIL_COUNT=0
    fi
}

# Glass and browser session. The install is not complete if
# the steward is up and the operator cannot open the shell.
# Absent units (a headless compose without those layers) are
# not a failure. Present-but-inactive is.
verify_operator_surface() {
    local code=""

    if unit_exists evo-ui.service; then
        if systemctl is-active evo-ui >/dev/null 2>&1; then
            EVO_UI_CHECK="ok"
        else
            EVO_UI_CHECK="inactive"
        fi
        code="$(curl -sS -o /dev/null -w '%{http_code}' \
            --connect-timeout 2 http://127.0.0.1/ 2>/dev/null || true)"
        if [[ ! "${code}" =~ ^[23][0-9][0-9]$ ]]; then
            code="$(curl -skS -o /dev/null -w '%{http_code}' \
                --connect-timeout 2 https://127.0.0.1/ 2>/dev/null || true)"
        fi
        if [[ "${code}" =~ ^[23][0-9][0-9]$ ]]; then
            SHELL_FETCH="ok"
        else
            SHELL_FETCH="refused"
        fi
    else
        EVO_UI_CHECK="absent"
        SHELL_FETCH="skipped"
    fi

    if unit_exists evo-kiosk.service; then
        local deadline
        deadline=$(( $(date +%s) + 30 ))
        while [[ $(date +%s) -lt ${deadline} ]]; do
            if systemctl is-active evo-kiosk >/dev/null 2>&1; then
                break
            fi
            sleep 1
        done
        if systemctl is-active evo-kiosk >/dev/null 2>&1; then
            EVO_KIOSK_CHECK="ok"
        else
            EVO_KIOSK_CHECK="inactive"
        fi
    else
        EVO_KIOSK_CHECK="absent"
    fi
}

# Storage-USB provisioning invariant: bootstrap Step 1g must
# have landed the wrapper at /usr/local/bin/evo-usb-mount
# (executable, mode 0755), the sudoers grant at
# /etc/sudoers.d/evo-storage-usb (mode 0440), the per-plugin
# state directory at /var/lib/evo/plugins/org.evoframework.
# storage.usb/, and every required binary on PATH (mount /
# umount / blockdev / fsck.vfat / fsck.exfat / ntfsfix /
# e2fsck / eject).
#
# The plugin's Rust runtime lands in Steps 2-6; those verify
# admission via the socket-count check already in the
# post-condition. THIS check covers what Step 1 owns: the
# provisioning surface the plugin will exec against.
#
# The `not-implemented` (exit 42) probe against the wrapper's
# `--version` action confirms the wrapper is invocable via
# sudo through the sudoers grant. The version string is
# stable across Steps 2-6 wrapper changes.
verify_storage_usb_provisioning() {
    STORAGE_USB_WRAPPER_OK="unknown"
    STORAGE_USB_SUDOERS_OK="unknown"
    STORAGE_USB_STATE_DIR_OK="unknown"
    STORAGE_USB_BINARIES_OK="unknown"

    # Wrapper — exists, mode 0755, --version returns exit 0 and
    # prints the stable version tag. Accepted versions:
    #   evo-usb-mount 7 — current. Force detach is systemd-run
    #                     as a child of PID 1, then umount -i -l.
    #   evo-usb-mount 5 — host-ns attach; NTFS via ntfs-3g.
    #   evo-usb-mount 4 — systemd-mount --type as given (NTFS
    #                     hits ntfs3 and rejects §2 options).
    #   evo-usb-mount 3 — raw mount(8) inside the steward unit.
    #   evo-usb-mount 2 — Step 4 argv + allowlist.
    #   evo-usb-mount 1 — Step 1 stub (argv-validate only, all
    #                     actions exit 42). Accepted so a rolling
    #                     upgrade does not hard-fail; bootstrap
    #                     installs the newer wrapper over the older.
    if [[ -x /usr/local/bin/evo-usb-mount ]]; then
        local ver
        ver="$(/usr/local/bin/evo-usb-mount --version 2>/dev/null || true)"
        if [[ "${ver}" == "evo-usb-mount 7" ]] \
           || [[ "${ver}" == "evo-usb-mount 5" ]] \
           || [[ "${ver}" == "evo-usb-mount 4" ]] \
           || [[ "${ver}" == "evo-usb-mount 3" ]] \
           || [[ "${ver}" == "evo-usb-mount 2" ]] \
           || [[ "${ver}" == "evo-usb-mount 1" ]]; then
            STORAGE_USB_WRAPPER_OK="ok"
        else
            STORAGE_USB_WRAPPER_OK="wrong_version:${ver}"
        fi
    else
        STORAGE_USB_WRAPPER_OK="missing_or_not_executable"
    fi

    # Sudoers grant — file present + mode 0440 + owner root.
    if [[ -f /etc/sudoers.d/evo-storage-usb ]]; then
        local mode
        mode="$(stat -c '%a' /etc/sudoers.d/evo-storage-usb 2>/dev/null || echo unknown)"
        if [[ "${mode}" == "440" ]]; then
            STORAGE_USB_SUDOERS_OK="ok"
        else
            STORAGE_USB_SUDOERS_OK="wrong_mode:${mode}"
        fi
    else
        STORAGE_USB_SUDOERS_OK="missing"
    fi

    # Per-plugin state directory (aliases.toml lives here at
    # Step 6). Owner + mode enforcement happens at install
    # time; post-condition just checks presence + ownership.
    if [[ -d /var/lib/evo/plugins/org.evoframework.storage.usb/state ]]; then
        STORAGE_USB_STATE_DIR_OK="ok"
    else
        STORAGE_USB_STATE_DIR_OK="missing"
    fi

    # Binary union — every tool the plugin's wrapper actions
    # will exec (per USB-STORAGE.md §2 matrix + §9 safe-remove).
    local missing_bins=()
    # systemd-run + fusermount3: Force lazy-detach asks PID 1
    # to run fusermount -uz (then umount -l). nsenter cannot:
    # RestrictNamespaces=yes. systemd-run is the same bus as
    # systemd-mount --collect.
    for bin in mount umount systemd-run fusermount3 blockdev fsck.vfat fsck.exfat ntfsfix e2fsck eject lsblk findmnt; do
        if ! command -v "${bin}" >/dev/null 2>&1; then
            missing_bins+=("${bin}")
        fi
    done
    if [[ ${#missing_bins[@]} -eq 0 ]]; then
        STORAGE_USB_BINARIES_OK="ok"
    else
        STORAGE_USB_BINARIES_OK="missing:${missing_bins[*]}"
    fi

    if [[ "${STORAGE_USB_WRAPPER_OK}" == "ok" \
       && "${STORAGE_USB_SUDOERS_OK}" == "ok" \
       && "${STORAGE_USB_STATE_DIR_OK}" == "ok" \
       && "${STORAGE_USB_BINARIES_OK}" == "ok" ]]; then
        STORAGE_USB_PROVISIONING_CHECK="ok"
    else
        STORAGE_USB_PROVISIONING_CHECK="degraded"
        echo "" >&2
        echo "FAIL: storage.usb provisioning incomplete." >&2
        echo "      wrapper : ${STORAGE_USB_WRAPPER_OK}" >&2
        echo "      sudoers : ${STORAGE_USB_SUDOERS_OK}" >&2
        echo "      state   : ${STORAGE_USB_STATE_DIR_OK}" >&2
        echo "      binaries: ${STORAGE_USB_BINARIES_OK}" >&2
        echo "      Re-run bootstrap without EVO_INSTALL_STORAGE_USB=0, or" >&2
        echo "      apt-install the missing binaries manually." >&2
    fi
}

# LAN-discovery invariant: `avahi-daemon` publishes the SMB
# service via mDNS (`_smb._tcp`); `nmbd` publishes the NetBIOS
# name. Both are required for the device to appear in Ubuntu /
# Finder / Windows network browsers under its hostname. An
# install that leaves either one inactive silently degrades LAN
# visibility — the class the operator hit fleet-wide when an
# earlier bootstrap step disabled avahi.
verify_lan_discovery_daemons_up() {
    local avahi nmbd
    avahi="$(systemctl is-active avahi-daemon.service 2>/dev/null || echo unknown)"
    nmbd="$(systemctl is-active nmbd.service 2>/dev/null || echo unknown)"
    LAN_DISCOVERY_AVAHI="${avahi}"
    LAN_DISCOVERY_NMBD="${nmbd}"
    if [[ "${avahi}" == "active" && "${nmbd}" == "active" ]]; then
        LAN_DISCOVERY_CHECK="ok"
    else
        LAN_DISCOVERY_CHECK="degraded"
        echo "" >&2
        echo "FAIL: LAN discovery degraded." >&2
        [[ "${avahi}" != "active" ]] && \
            echo "      avahi-daemon.service is '${avahi}' — SMB will not appear via mDNS." >&2
        [[ "${nmbd}" != "active" ]] && \
            echo "      nmbd.service is '${nmbd}' — SMB will not appear via NetBIOS." >&2
        echo "      Fix: sudo systemctl enable --now avahi-daemon.service nmbd.service" >&2
    fi
}

# LAN-identity invariant: the SMB server's `netbios name` in
# `/etc/samba/smb.conf` MUST equal the OS hostname read at
# post-condition time. This closes the class that caused the
# fleet-wide `netbios name = EvoDevice` collision: the plugin
# is now supposed to derive the name from
# `/proc/sys/kernel/hostname` at every apply, and this
# assertion verifies the rendered conf carries the correct
# value. If the plugin has been admitted but the file still
# names the last-resort default (or any other mismatch), we
# refuse the install.
#
# smb-server may be disabled by policy — in that case there is
# no `netbios name` line to check and we skip.
verify_smb_netbios_matches_hostname() {
    local conf="/etc/samba/smb.conf"
    if [[ ! -r "${conf}" ]]; then
        SMB_NETBIOS_CHECK="skipped_no_smb_conf"
        return 0
    fi
    local live_hostname netbios_in_conf
    live_hostname="$(cat /proc/sys/kernel/hostname 2>/dev/null || true)"
    netbios_in_conf="$(awk -F'=' '
        /^\[/ { in_global = ($0 == "[global]"); next }
        in_global && $1 ~ /^[[:space:]]*netbios[[:space:]]+name[[:space:]]*$/ {
            gsub(/^[[:space:]]+|[[:space:]]+$/, "", $2)
            print $2
            exit
        }
    ' "${conf}")"
    if [[ -z "${netbios_in_conf}" ]]; then
        SMB_NETBIOS_CHECK="skipped_no_netbios_line"
        return 0
    fi
    if [[ "${netbios_in_conf}" == "${live_hostname}" ]]; then
        SMB_NETBIOS_CHECK="ok"
    else
        SMB_NETBIOS_CHECK="mismatch"
        echo "" >&2
        echo "FAIL: /etc/samba/smb.conf carries 'netbios name = ${netbios_in_conf}'" >&2
        echo "      but /proc/sys/kernel/hostname is '${live_hostname}'." >&2
        echo "      The LAN-identity invariant requires them to match." >&2
        echo "      Trigger a re-apply of the smb-server plugin so the" >&2
        echo "      renderer picks up the live hostname:" >&2
        echo "        evo-plugin-tool ... network.smb_server.apply ..." >&2
        echo "      Or run: sudo systemctl restart evo && sleep 5 && re-check." >&2
    fi
}

# Path the rendered ALSA config landed at. bootstrap.sh owns
# writing it; the post-condition only reads it back.
ASOUND_CONF_PATH_POST="/etc/asound.conf"

# The card that was actually written, read back from the
# rendered asound.conf rather than re-derived. If the probe is
# going to tell the operator their output does not open, it has
# to name the card the system is really pointed at — a second
# detection run here could disagree with what bootstrap wrote
# and send them chasing the wrong device. Falls back to an
# explicit --card override, then to empty.
chosen_audio_card() {
    local card=""
    if [[ -r "${ASOUND_CONF_PATH_POST}" ]]; then
        card="$(awk -F'"' '/^[[:space:]]*card[[:space:]]+"/ { print $2; exit }' \
            "${ASOUND_CONF_PATH_POST}" 2>/dev/null)"
    fi
    if [[ -z "${card}" ]]; then
        card="${EVO_INSTALL_AUDIO_CARD}"
    fi
    printf '%s' "${card}"
}

# Active PCM playback-path probe at post-condition time. The
# bootstrap-tier probe runs against pcm.evo before the steward
# starts; this one runs AFTER the steward + plugin admission +
# delivery.alsa's drop-in rewrite (if any), so it observes the
# operator-visible final state. EBUSY from MPD holding the PCM
# is reported as `busy` — that proves the chain opens; only
# open-failure (`No such device`, `Cannot get card index`, etc.)
# is the regression class the gate must catch.
verify_pcm_playback() {
    local probe_wav=""
    if [[ -f "${STAGE_DIR}/dist/alsa/silent-probe.wav" ]]; then
        probe_wav="${STAGE_DIR}/dist/alsa/silent-probe.wav"
    elif [[ -f /usr/share/sounds/alsa/Front_Center.wav ]]; then
        probe_wav="/usr/share/sounds/alsa/Front_Center.wav"
    fi
    if ! command -v aplay >/dev/null 2>&1; then
        PCM_PLAYBACK_PROBE="skipped_no_aplay"
        return 0
    fi
    if [[ -z "${probe_wav}" ]]; then
        PCM_PLAYBACK_PROBE="skipped_no_probe_wav"
        return 0
    fi
    local probe_out probe_exit
    set +e
    probe_out="$(aplay -D evo --dump-hw-params "${probe_wav}" 2>&1)"
    probe_exit=$?
    set -e
    if [[ ${probe_exit} -eq 0 ]] \
        && printf '%s' "${probe_out}" | grep -q '^HW Params of device "evo":'; then
        PCM_PLAYBACK_PROBE="ok"
    elif printf '%s' "${probe_out}" | grep -qiE 'device or resource busy|EBUSY'; then
        PCM_PLAYBACK_PROBE="busy"
    else
        PCM_PLAYBACK_PROBE="fail"
        local chosen_card
        chosen_card="$(chosen_audio_card)"
        echo "WARN: pcm.evo did not open for playback on this host." >&2
        echo "      card written into ${ASOUND_CONF_PATH_POST}: ${chosen_card:-<unreadable>}" >&2
        printf '%s\n' "${probe_out}" | head -5 | sed 's/^/      /' >&2
        echo "      playback devices this host reports:" >&2
        if command -v aplay >/dev/null 2>&1; then
            # Same locale rule as the detector: parse and show
            # the C-locale output, not the host's translation.
            LC_ALL=C aplay -l 2>&1 | sed 's/^/        /' >&2
        else
            echo "        (aplay not on PATH)" >&2
        fi
        echo "      The install continues. Choose the listening device in" >&2
        echo "      Settings → System → Audio, or re-run with --card <NAME>." >&2
    fi
}

# -------- Music-library hash verification --------
MUSIC_HASH_PRE=""
MUSIC_HASH_POST=""
MUSIC_HASH_PRESERVED="true"
MUSIC_HASH_CHANGED="false"

verify_music_hashes_preserved() {
    MUSIC_HASH_POST="$(snapshot_music_hashes /var/lib/evo/music)"
    if [[ "${MUSIC_HASH_PRE}" == "${MUSIC_HASH_POST}" ]]; then
        MUSIC_HASH_PRESERVED="true"
    else
        MUSIC_HASH_PRESERVED="false"
        echo "FAIL: music library hash diverged" >&2
        echo "      pre  = ${MUSIC_HASH_PRE}" >&2
        echo "      post = ${MUSIC_HASH_POST}" >&2
    fi
}

# -------- Evidence emission --------
emit_evidence() {
    local out_path="${EVO_INSTALL_EVIDENCE_OUT}"
    if [[ -z "${out_path}" ]]; then
        install -d -m 0755 -o root -g root /var/lib/evo/evidence
        out_path="/var/lib/evo/evidence/${PRIMITIVE_ID}-${ARCH}.toml"
    else
        install -d -m 0755 -o root -g root "$(dirname "${out_path}")"
    fi

    local end_ns end_utc elapsed_ms
    end_ns="$(date -u +%s%N)"
    end_utc="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    elapsed_ms=$(( (end_ns - START_NS) / 1000000 ))

    local service_active_bool="false"
    if [[ "${ACTIVE_STATE}" == "active" ]]; then
        service_active_bool="true"
    fi

    local music_hash_pre_field="\"\""
    if [[ -n "${MUSIC_HASH_PRE}" ]]; then
        music_hash_pre_field="\"${MUSIC_HASH_PRE}\""
    fi
    local music_hash_post_field="\"\""
    if [[ -n "${MUSIC_HASH_POST}" ]]; then
        music_hash_post_field="\"${MUSIC_HASH_POST}\""
    fi

    # Compose the unsigned evidence record. Signing happens
    # below if EVO_ACCEPTANCE_SIGNING_KEY is set.
    local body_path="${WORK_DIR}/evidence-body.toml"
    cat > "${body_path}" <<EOF
schema_version = 1
primitive = "${PRIMITIVE_ID}"
architecture = "${ARCH}"
ran_at_utc = "${end_utc}"
started_at_utc = "${START_UTC}"
elapsed_ms = ${elapsed_ms}
mode = "${MODE}"
keep_music = $([[ "${KEEP_MUSIC}" == "1" ]] && echo true || echo false)
bundle_url = "${BUNDLE_URL}"
bundle_sha256 = "${BUNDLE_SHA256:-}"
bundle_size_bytes = ${BUNDLE_SIZE}

[post_condition]
service_active = ${service_active_bool}
plugins_admitted_count = ${PLUGINS_ADMITTED}
plugins_expected_count = ${PLUGINS_EXPECTED}
admission_failures = ${ADMISSION_FAILURES}
subject_not_declared = "${NOT_DECLARED}"
catalogue_source = "${CATALOGUE_SOURCE:-unknown}"
music_library_hash_pre = ${music_hash_pre_field}
music_library_hash_post = ${music_hash_post_field}
music_library_hash_preserved = ${MUSIC_HASH_PRESERVED}
music_library_hash_changed = ${MUSIC_HASH_CHANGED}
pcm_playback_probe = "${PCM_PLAYBACK_PROBE}"
smb_netbios_check = "${SMB_NETBIOS_CHECK:-unknown}"
lan_discovery_check = "${LAN_DISCOVERY_CHECK:-unknown}"
lan_discovery_avahi = "${LAN_DISCOVERY_AVAHI:-unknown}"
lan_discovery_nmbd = "${LAN_DISCOVERY_NMBD:-unknown}"
storage_usb_provisioning_check = "${STORAGE_USB_PROVISIONING_CHECK:-unknown}"
storage_usb_wrapper = "${STORAGE_USB_WRAPPER_OK:-unknown}"
storage_usb_sudoers = "${STORAGE_USB_SUDOERS_OK:-unknown}"
storage_usb_state_dir = "${STORAGE_USB_STATE_DIR_OK:-unknown}"
storage_usb_binaries = "${STORAGE_USB_BINARIES_OK:-unknown}"

EOF

    # Signature block. Signed when EVO_ACCEPTANCE_SIGNING_KEY
    # is set; otherwise a placeholder records the run as
    # unsigned (the validation harness re-runs with a key for
    # the release-cut preflight).
    if [[ -n "${EVO_ACCEPTANCE_SIGNING_KEY}" && -r "${EVO_ACCEPTANCE_SIGNING_KEY}" ]]; then
        local sig_bin sig_b64
        sig_bin="${WORK_DIR}/evidence.sig"
        if openssl pkeyutl -sign \
                -inkey "${EVO_ACCEPTANCE_SIGNING_KEY}" \
                -rawin -in "${body_path}" \
                -out "${sig_bin}" >/dev/null 2>&1; then
            sig_b64="$(base64 -w0 < "${sig_bin}")"
            cat > "${out_path}" <<EOF
$(cat "${body_path}")
[signature]
key_id = "evo-acceptance-signing"
ed25519_b64 = "${sig_b64}"
EOF
        else
            echo "  WARN: evidence signing failed; writing unsigned record" >&2
            cat > "${out_path}" <<EOF
$(cat "${body_path}")
[signature]
key_id = "evo-acceptance-signing"
ed25519_b64 = "UNSIGNED_SIGNING_ERROR"
EOF
        fi
    else
        cat > "${out_path}" <<EOF
$(cat "${body_path}")
[signature]
key_id = "evo-acceptance-signing"
ed25519_b64 = "UNSIGNED_OPERATOR_RUN"
EOF
    fi
    chmod 0644 "${out_path}"
    echo "Evidence: ${out_path}"
}

# -------- Mode dispatch --------
init_work_dir

case "${MODE}" in
    install)
        echo "[1/7] fetch bundle ..."     ; fetch_and_verify_bundle ; echo "  ok (sha256: ${BUNDLE_SHA256})"
        echo "[2/7] extract bundle ..."   ; extract_bundle          ; echo "  ok"
        preflight_housekeeping
        echo "[3/7] system packages (baseline + per-plugin prerequisites, parity-verified) ..." ; ensure_system_packages ; echo "  ok"
        echo "[4/7] stop prior steward ..." ; stop_prior_steward    ; echo "  ok"
        echo "[5/7] /opt/evo (binaries + plugins + catalogue) ..." ; place_opt_evo  ; echo "  ok"
        echo "[6/7] /etc/evo + sudoers + drop-ins + trust roots + music-library boilerplate + evo-plugin-tool ..." ; install_main_systemd_unit ; invoke_bootstrap_placement ; write_installed_record ; TMPDIR="${WORK_DIR}" place_plugin_tool ; echo "  ok"
        echo "[7/7] start + verify ..."   ; start_operator_surface ; verify_post_condition
        ;;
    reinstall)
        echo "[1/8] fetch bundle ..."    ; fetch_and_verify_bundle ; echo "  ok (sha256: ${BUNDLE_SHA256})"
        echo "[2/8] extract bundle ..."  ; extract_bundle          ; echo "  ok"
        echo "[3/8] vanilla Debian: upgrade, installer packages, packaged configuration (nothing removed yet) ..."
        keep_music_begin ; vanilla_prepare ; echo "  ok"
        echo "[4/8] FULL WIPE (binaries + config + state$([[ "${KEEP_MUSIC}" == "1" ]] && echo "; the music library is set aside" || echo " + music")) ..."
        keep_music_set_aside_step ; wipe_full ; apply_packaged_conffiles "${WORK_DIR}/packaged-conffiles" ; echo "  ok"
        echo "[5/8] /opt/evo ..."        ; place_opt_evo           ; echo "  ok"
        echo "[6/8] /etc/evo + sudoers + drop-ins + trust roots + music-library boilerplate + evo-plugin-tool ..." ; install_main_systemd_unit ; invoke_bootstrap_placement ; write_installed_record ; TMPDIR="${WORK_DIR}" place_plugin_tool ; echo "  ok"
        echo "[7/8] start + verify ..."  ; start_operator_surface ; verify_post_condition
        echo "[8/8] music library ..."   ; keep_music_end_step
        ;;
    upgrade)
        echo "[1/9] snapshot music library hashes (local filesystem; USB/NAS mounts excluded) ..." ; MUSIC_HASH_PRE="$(snapshot_music_hashes /var/lib/evo/music)" ; echo "  ok (sha256: ${MUSIC_HASH_PRE})"
        echo "[2/9] fetch bundle ..."    ; fetch_and_verify_bundle ; echo "  ok (sha256: ${BUNDLE_SHA256})"
        echo "[3/9] extract bundle ..."  ; extract_bundle          ; echo "  ok"
        echo "[4/9] operating system (update, upgrade; configuration files kept) and the bundle's packages ..." ; upgrade_os_packages ; ensure_system_packages ; echo "  ok"
        echo "[5/9] stop prior steward (state stays) ..." ; stop_prior_steward ; echo "  ok"
        echo "[6/9] /opt/evo (steward, plugins, catalogue, UI replaced) ..." ; upgrade_ui_clear_stale ; place_opt_evo ; upgrade_ui_prune_releases ; echo "  ok"
        echo "[7/9] /etc/evo placement + sudoers + drop-ins + boot + kiosk + evo-plugin-tool ..." ; install_main_systemd_unit ; invoke_bootstrap_placement ; write_installed_record ; TMPDIR="${WORK_DIR}" place_plugin_tool ; echo "  ok"
        echo "[8/9] start + verify ..."  ; start_operator_surface ; verify_post_condition
        echo "[9/9] verify music library byte-equal ..." ; verify_music_hashes_preserved
        ;;
    wipe-config)
        echo "[1/8] snapshot music library hashes (local filesystem; USB/NAS mounts excluded) ..." ; MUSIC_HASH_PRE="$(snapshot_music_hashes /var/lib/evo/music)" ; echo "  ok (sha256: ${MUSIC_HASH_PRE})"
        echo "[2/8] fetch bundle ..."    ; fetch_and_verify_bundle ; echo "  ok (sha256: ${BUNDLE_SHA256})"
        echo "[3/8] extract bundle ..."  ; extract_bundle          ; echo "  ok"
        preflight_housekeeping
        echo "[4/8] system packages (baseline + per-plugin prerequisites, parity-verified) ..." ; ensure_system_packages ; echo "  ok"
        echo "[5/8] CONFIG WIPE (binaries + config + state, music preserved) ..."
        wipe_config ; echo "  ok"
        echo "[6/8] /opt/evo ..."        ; place_opt_evo           ; echo "  ok"
        echo "[7/8] /etc/evo + sudoers + drop-ins + trust roots + music-library boilerplate + evo-plugin-tool ..." ; install_main_systemd_unit ; invoke_bootstrap_placement ; write_installed_record ; TMPDIR="${WORK_DIR}" place_plugin_tool ; echo "  ok"
        echo "[8/8] start + verify + music library byte-equal ..."  ; start_operator_surface ; verify_post_condition ; verify_music_hashes_preserved
        ;;
    wipe-user-data)
        echo "[1/7] snapshot music library hashes (local filesystem; USB/NAS mounts excluded) ..." ; MUSIC_HASH_PRE="$(snapshot_music_hashes /var/lib/evo/music)" ; echo "  ok (sha256: ${MUSIC_HASH_PRE})"
        echo "[2/7] fetch bundle (for /etc/evo baseline) ..." ; fetch_and_verify_bundle ; echo "  ok (sha256: ${BUNDLE_SHA256})"
        echo "[3/7] extract bundle ..."   ; extract_bundle          ; echo "  ok"
        preflight_housekeeping
        echo "[4/7] USER-DATA VACUUM (operator-generated state, /etc/evo overrides reset; binaries + music preserved) ..."
        wipe_user_data ; echo "  ok"
        echo "[5/7] /etc/evo baseline (re-apply) + drop-ins + sudoers + music-library boilerplate ..." ; install_main_systemd_unit ; invoke_bootstrap_placement ; echo "  ok"
        echo "[6/7] start + verify ..."   ; start_operator_surface ; verify_post_condition
        echo "[7/7] verify music library byte-equal ..." ; verify_music_hashes_preserved
        ;;
esac

# Last check before the verdict: see verify_steward_journal.
verify_steward_journal

echo ""
echo "  service:               ${ACTIVE_STATE}"
echo "  plugins admitted:      ${PLUGINS_ADMITTED} (expected ${PLUGINS_EXPECTED})"
echo "  admission failures:    ${ADMISSION_FAILURES}"
echo "  not-declared warnings: ${NOT_DECLARED}"
echo "  catalogue source:      ${CATALOGUE_SOURCE:-unknown}"
echo "  journal fail hits:     ${JOURNAL_FAIL_COUNT}"
echo "  pcm.evo playback:      ${PCM_PLAYBACK_PROBE}"
echo "  evo-ui:                ${EVO_UI_CHECK}"
echo "  evo-kiosk:             ${EVO_KIOSK_CHECK}"
echo "  shell fetch:           ${SHELL_FETCH}"
if [[ "${MODE}" == "wipe-config" || "${MODE}" == "wipe-user-data" || "${MODE}" == "upgrade" || "${KEEP_MUSIC}" == "1" ]]; then
    echo "  music library hash:    ${MUSIC_HASH_PRESERVED} (pre=${MUSIC_HASH_PRE} post=${MUSIC_HASH_POST})"
fi
if [[ "${JOURNAL_FAIL_COUNT}" -gt 0 ]]; then
    echo ""
    echo "  journal fail lines:"
    printf '%s\n' "${JOURNAL_FAIL_HITS}" | sed 's/^/    /'
fi
echo ""

POST_OK=1
if [[ "${ACTIVE_STATE}" != "active" ]]; then POST_OK=0; fi
if [[ "${PLUGINS_ADMITTED}" -lt 1 ]]; then POST_OK=0; fi
# Bundle-declared plugin set must fully admit. A green
# "9 of 18" post-condition is how --mode=reinstall previously
# wiped shares/smb-server/notifications and left UI shelves
# dead while still exiting 0.
if [[ "${PLUGINS_EXPECTED}" -lt 1 ]]; then POST_OK=0; fi
if [[ "${PLUGINS_ADMITTED}" -lt "${PLUGINS_EXPECTED}" ]]; then POST_OK=0; fi
if [[ "${ADMISSION_FAILURES}" -ne 0 ]]; then POST_OK=0; fi
# A measured, non-zero count fails. `unmeasured` is not a count and
# does not pass as one: it is reported as such and gates nothing.
if [[ "${NOT_DECLARED}" =~ ^[0-9]+$ && "${NOT_DECLARED}" -ne 0 ]]; then POST_OK=0; fi
# The catalogue the steward started from must be the configured one.
# `lkg` and `builtin` mean it fell back; `unknown` means it was not read.
if [[ "${CATALOGUE_SOURCE:-unknown}" != "configured" ]]; then POST_OK=0; fi
if [[ "${JOURNAL_FAIL_COUNT}" -gt 0 ]]; then POST_OK=0; fi
# The PCM playback-path probe is evidence, not a gate. It was
# a gate, and it cost a working install: a box whose only
# enumerated output is HDMI can have the steward active and
# every declared plugin admitted, and still not open pcm.evo —
# so the operator got a FAIL banner and a pointer back to curl
# for a machine that was, in fact, installed and running. The
# listening device is an operator choice made in Settings →
# System → Audio; the install's job is to leave them a system
# on which to make it.
#
# What still fails the primitive is unchanged and sits above and
# below this line: a steward that is not active, short or failed
# admission, journal failures, a netbios mismatch, degraded LAN
# discovery, degraded USB provisioning. Those are the install
# not having worked. A DAC that is not plugged in is not.
#
# The probe's verdict rides the evidence record either way, and
# `fail` prints a WARN naming the card and what the host does
# report — see verify_pcm_playback.
# LAN-identity invariant. `mismatch` is a wire-visible defect
# (the fleet would collide on `netbios name = EvoDevice` or on
# any other stale value). The `skipped_*` states name a
# structural absence (no smb.conf yet, or the plugin has been
# disabled by policy) and are not a failure.
if [[ "${SMB_NETBIOS_CHECK:-unknown}" == "mismatch" ]]; then POST_OK=0; fi
# LAN-discovery invariant. `degraded` means either avahi or
# nmbd (or both) is inactive at install-complete — the class
# that silently hides the device from Ubuntu / Finder / Windows
# network browsers. Refuse the install so the bootstrap-tier
# step 2.7 has to have activated both.
if [[ "${LAN_DISCOVERY_CHECK:-unknown}" == "degraded" ]]; then POST_OK=0; fi
# Storage-USB provisioning invariant. `degraded` means the
# bootstrap-tier Step 1g did not land one or more of: the
# wrapper at /usr/local/bin/evo-usb-mount, the sudoers grant at
# /etc/sudoers.d/evo-storage-usb, the per-plugin state dir, or
# the union of FS-repair binaries. The plugin's mount / repair
# / eject verbs will fail at runtime without these — refuse
# the install so the deploy cannot silently declare success on
# a rig where the block-storage privilege path is broken.
if [[ "${STORAGE_USB_PROVISIONING_CHECK:-unknown}" == "degraded" ]]; then POST_OK=0; fi
# Glass and browser. A present unit that is not active, or a
# shell that refuses, is the install handing back a box the
# operator cannot use. An absent unit passes only when the bundle
# held none of the parts that place it (see below).
if [[ "${EVO_UI_CHECK:-absent}" == "inactive" ]]; then POST_OK=0; fi
if [[ "${SHELL_FETCH:-skipped}" == "refused" ]]; then POST_OK=0; fi
if [[ "${EVO_KIOSK_CHECK:-absent}" == "inactive" ]]; then POST_OK=0; fi
# "absent" is a pass only for a bundle that never held the unit's
# parts. A bundle that carried the UI runtime must leave evo-ui active;
# one that carried the kiosk installer must leave evo-kiosk active.
# Otherwise a box with no browser session and no glass installs green.
if [[ "${UI_RUNTIME_IN_BUNDLE:-0}" == "1" && "${EVO_UI_CHECK:-absent}" != "ok" ]]; then POST_OK=0; fi
if [[ "${KIOSK_INSTALLER_IN_BUNDLE:-0}" == "1" && "${EVO_KIOSK_CHECK:-absent}" != "ok" ]]; then POST_OK=0; fi
if [[ "${MODE}" == "wipe-config" || "${MODE}" == "wipe-user-data" || "${MODE}" == "upgrade" || "${KEEP_MUSIC}" == "1" ]]; then
    if [[ "${MUSIC_HASH_PRESERVED}" != "true" ]]; then POST_OK=0; fi
fi

emit_evidence

if [[ "${POST_OK}" -eq 1 ]]; then
    echo "=== evo-install.sh ${MODE} complete ==="
    echo "Service active. ${PLUGINS_ADMITTED} plugins admitted."
    echo ""
    echo "Next steps:"
    echo "  - Inspect: systemctl status evo"
    echo "  - Operator wizard: evo-plugin-tool admin device identity show"
    if [[ "${MODE}" != "wipe-user-data" ]]; then
        echo "  - Music library: /var/lib/evo/music/{INTERNAL,USB,NAS}"
    fi
    exit 0
else
    echo "FAIL: post-condition verification failed" >&2
    echo "      Check: journalctl -u evo --no-pager -n 80" >&2
    exit 5
fi
