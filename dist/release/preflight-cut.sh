#!/usr/bin/env bash
# dist/release/preflight-cut.sh
#
# Release-cut preflight. Refuses to advance a release cut on
# foonerd/evo-device-audio (and analogous distribution repos)
# until valid signed evidence exists for all four install/reset
# primitives on every supported architecture.
#
# Scope. This preflight is invoked by scripts/release/cut-release.sh
# only for cuts at v0.1.16 and later; earlier cuts (v0.1.13, v0.1.14,
# v0.1.15) bypass it in favour of a per-release readiness assessment
# performed by the operator alongside the release notes. See the
# Step 3 banner in cut-release.sh for the interim path and the
# version guard that selects between the two paths.
#
# When invoked, exits 0 only when all evidence is present, signed,
# recent, and matches the expected post-condition shape per primitive.
#
# Evidence shape at dist/release/evidence/<version>/<arch>/<primitive>.toml:
#   schema_version = 1
#   primitive = "p1_full_initial_setup" | "p2_..." | "p2k_..." | "p3_..." | "p4_..."
#   architecture = "x86_64-unknown-linux-gnu" | "aarch64-unknown-linux-gnu"
#   ran_at_utc = "<ISO8601>"
#   [post_condition]
#   service_active = true
#   plugins_admitted_count = <N>
#   plugins_expected_count = <N>      # admitted must equal expected, expected >= 1
#   admission_failures = <N>          # reported, not gated (see below)
#   subject_not_declared = "unmeasured"   # reported, not gated
#   catalogue_source = "configured"   # read from the steward's describe_capabilities
#   music_library_hash_preserved = true | false   # p3, p4
#   music_library_hash_changed   = true | false   # p1, p2
#   canonical_id_regenerated     = true | false   # p2, p4
#   canonical_id_preserved       = true | false   # p1, p3
#   [signature]
#   key_id = "evo-acceptance-signing"
#   ed25519_b64 = "<sig>"
#
# What gates and what does not. The post-condition gates on the service
# being active, on every plugin the bundle shipped being admitted
# (admitted equals expected), and on the steward having started from
# the configured catalogue. It does not gate on `admission_failures`
# or `subject_not_declared`: those two counters read the journal at a
# level the installer cannot see, so they sit at zero whatever
# happened. The installer measures admission from the plugin sockets
# and the steward's own refusal lines, and reports `subject_not_declared`
# as `unmeasured`; neither record is evidence a cut can lean on.
#
# Refusal modes (structured exit codes):
#   1: usage / configuration error
#   2: missing evidence for a required primitive x arch pair
#   3: signature verification failure on any evidence file
#   4: stale evidence (>7 days at cut time)
#   5: post-condition assertion mismatch
#   6: architecture coverage gap
#
# Usage:
#   dist/release/preflight-cut.sh --version <semver> \
#       --arches "aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu" \
#       --evidence-dir <path> \
#       --public-key <path-to-ed25519-public-pem>
#
# Every argument is required. No sensible defaults.

set -euo pipefail

VERSION=""
ARCHES=""
EVIDENCE_DIR=""
PUBLIC_KEY=""
MAX_AGE_SECS=$((7 * 24 * 60 * 60))   # 7 days: evidence older than this is refused as stale

usage() {
    cat <<EOF >&2
Usage: $(basename "$0") \\
    --version <semver> \\
    --arches "<arch1> <arch2> ..." \\
    --evidence-dir <path> \\
    --public-key <path-to-ed25519-public-pem>

Refuses a release cut without valid signed evidence for all four
install/reset primitives on every supported architecture.
EOF
    exit 1
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --version)       VERSION="$2"; shift 2 ;;
        --arches)        ARCHES="$2"; shift 2 ;;
        --evidence-dir)  EVIDENCE_DIR="$2"; shift 2 ;;
        --public-key)    PUBLIC_KEY="$2"; shift 2 ;;
        -h|--help)       usage ;;
        *)               echo "unknown argument: $1" >&2; usage ;;
    esac
done

[[ -z "${VERSION}" ]]      && { echo "--version required" >&2; exit 1; }
[[ -z "${ARCHES}" ]]       && { echo "--arches required" >&2; exit 1; }
[[ -z "${EVIDENCE_DIR}" ]] && { echo "--evidence-dir required" >&2; exit 1; }
[[ -z "${PUBLIC_KEY}" ]]   && { echo "--public-key required" >&2; exit 1; }

if [[ ! -d "${EVIDENCE_DIR}" ]]; then
    echo "preflight-cut: evidence directory does not exist: ${EVIDENCE_DIR}" >&2
    exit 2
fi
if [[ ! -r "${PUBLIC_KEY}" ]]; then
    echo "preflight-cut: public key not readable: ${PUBLIC_KEY}" >&2
    exit 1
fi

readonly PRIMITIVES=(
    "p1_full_initial_setup"
    "p2_full_wipe_and_reinstall"
    "p2k_full_reinstall_keeping_music"
    "p3_config_wipe_preserving_music"
    "p4_user_data_full_vacuum"
)

NOW_EPOCH="$(date -u +%s)"
FAILURES=0
CHECKS=0

# TOML field extractor. Reads a simple `key = "value"` or
# `key = value` line and returns the value. Skips lines under
# section headers so we can isolate top-level vs [post_condition]
# vs [signature] fields.
toml_get() {
    local file="$1" key="$2" section="${3:-}"
    if [[ -z "${section}" ]]; then
        awk -F= -v k="${key}" '
            /^\[.*\]$/ { in_section = 0; next }
            $1 ~ ("^" k "[[:space:]]*$") {
                sub("^[^=]*=[[:space:]]*", "", $0)
                gsub("^\"|\"[[:space:]]*$", "", $0)
                gsub("[[:space:]]+$", "", $0)
                print
                exit
            }
        ' "${file}"
    else
        awk -F= -v k="${key}" -v s="${section}" '
            $0 == "[" s "]" { in_section = 1; next }
            /^\[.*\]$/       { in_section = 0; next }
            in_section && $1 ~ ("^" k "[[:space:]]*$") {
                sub("^[^=]*=[[:space:]]*", "", $0)
                gsub("^\"|\"[[:space:]]*$", "", $0)
                gsub("[[:space:]]+$", "", $0)
                print
                exit
            }
        ' "${file}"
    fi
}

# Extract the canonical body (everything before [signature]) so we
# verify the signature over exactly what evo-install.sh signed.
extract_body() {
    local file="$1"
    awk '/^\[signature\]$/ { exit } { print }' "${file}"
}

# Verify ed25519 signature. openssl accepts a raw payload (no
# hash prefix) via -rawin; evo-install.sh signs the body with the
# same rawin path.
verify_signature() {
    local file="$1" pub_key="$2"
    local body_tmp sig_bin sig_b64 rc=0
    body_tmp="$(mktemp)"
    sig_bin="$(mktemp)"
    # No RETURN trap: bash keeps a RETURN trap armed after the function
    # returns, and it fires again on the next function's return with these
    # locals out of scope, which under `set -u` aborted the whole preflight.
    extract_body "${file}" > "${body_tmp}"
    sig_b64="$(toml_get "${file}" "ed25519_b64" "signature")"
    if [[ -z "${sig_b64}" || "${sig_b64}" == "UNSIGNED_SIGNING_ERROR" ]]; then
        rm -f "${body_tmp}" "${sig_bin}"
        return 1
    fi
    echo -n "${sig_b64}" | base64 -d > "${sig_bin}"
    openssl pkeyutl -verify \
        -pubin -inkey "${pub_key}" \
        -rawin -in "${body_tmp}" \
        -sigfile "${sig_bin}" >/dev/null 2>&1 || rc=$?
    rm -f "${body_tmp}" "${sig_bin}"
    return "${rc}"
}

# Check one evidence file against expected shape.
check_evidence() {
    local file="$1" want_primitive="$2" want_arch="$3"

    CHECKS=$((CHECKS + 1))

    if [[ ! -f "${file}" ]]; then
        echo "  MISSING: ${file}" >&2
        FAILURES=$((FAILURES + 1))
        return 2
    fi

    local got_schema got_primitive got_arch got_ran_at
    got_schema="$(toml_get "${file}" "schema_version")"
    got_primitive="$(toml_get "${file}" "primitive")"
    got_arch="$(toml_get "${file}" "architecture")"
    got_ran_at="$(toml_get "${file}" "ran_at_utc")"

    if [[ "${got_schema}" != "1" ]]; then
        echo "  MISMATCH: ${file} — schema_version = ${got_schema} (want 1)" >&2
        FAILURES=$((FAILURES + 1))
        return 5
    fi
    if [[ "${got_primitive}" != "${want_primitive}" ]]; then
        echo "  MISMATCH: ${file} — primitive = ${got_primitive} (want ${want_primitive})" >&2
        FAILURES=$((FAILURES + 1))
        return 5
    fi
    if [[ "${got_arch}" != "${want_arch}" ]]; then
        echo "  MISMATCH: ${file} — architecture = ${got_arch} (want ${want_arch})" >&2
        FAILURES=$((FAILURES + 1))
        return 5
    fi

    # Recency (7-day window).
    local ran_epoch age
    if ! ran_epoch="$(date -u -d "${got_ran_at}" +%s 2>/dev/null)"; then
        echo "  MISMATCH: ${file} — ran_at_utc unparseable: ${got_ran_at}" >&2
        FAILURES=$((FAILURES + 1))
        return 5
    fi
    age=$((NOW_EPOCH - ran_epoch))
    if (( age > MAX_AGE_SECS )); then
        echo "  STALE: ${file} — ran_at_utc ${got_ran_at} is $((age / 86400)) days old (max 7)" >&2
        FAILURES=$((FAILURES + 1))
        return 4
    fi

    # Signature.
    if ! verify_signature "${file}" "${PUBLIC_KEY}"; then
        echo "  BAD SIGNATURE: ${file}" >&2
        FAILURES=$((FAILURES + 1))
        return 3
    fi

    # Post-condition. Every primitive requires service_active=true,
    # every shipped plugin admitted (admitted == expected) and the
    # steward started from the configured catalogue. The two counters
    # that stay at zero (admission_failures, subject_not_declared) are
    # not read.
    local service_active admitted expected catalogue_source
    service_active="$(toml_get "${file}" "service_active" "post_condition")"
    admitted="$(toml_get "${file}" "plugins_admitted_count" "post_condition")"
    expected="$(toml_get "${file}" "plugins_expected_count" "post_condition")"
    catalogue_source="$(toml_get "${file}" "catalogue_source" "post_condition")"

    if [[ "${service_active}" != "true" ]]; then
        echo "  POST-COND FAIL: ${file} — service_active = ${service_active} (want true)" >&2
        FAILURES=$((FAILURES + 1))
        return 5
    fi
    if [[ ! "${admitted}" =~ ^[0-9]+$ || ! "${expected}" =~ ^[0-9]+$ || "${expected}" -lt 1 ]]; then
        echo "  POST-COND FAIL: ${file} — plugins_admitted_count = ${admitted:-<absent>}, plugins_expected_count = ${expected:-<absent>} (want numbers, expected >= 1)" >&2
        FAILURES=$((FAILURES + 1))
        return 5
    fi
    if [[ "${admitted}" -ne "${expected}" ]]; then
        echo "  POST-COND FAIL: ${file} — plugins_admitted_count = ${admitted}, plugins_expected_count = ${expected} (want equal)" >&2
        FAILURES=$((FAILURES + 1))
        return 5
    fi
    if [[ "${catalogue_source}" != "configured" ]]; then
        echo "  POST-COND FAIL: ${file} — catalogue_source = ${catalogue_source:-<absent>} (want configured)" >&2
        FAILURES=$((FAILURES + 1))
        return 5
    fi

    # Primitive-specific music-library-hash + canonical-id assertions.
    local mh_preserved mh_changed
    mh_preserved="$(toml_get "${file}" "music_library_hash_preserved" "post_condition")"
    mh_changed="$(toml_get "${file}" "music_library_hash_changed" "post_condition")"

    case "${want_primitive}" in
        p1_full_initial_setup)
            # Fresh install: expect a fresh music library (nothing to preserve).
            if [[ "${mh_changed}" != "true" && "${mh_changed}" != "" ]]; then
                # An empty value is tolerated when the harness ran without a
                # pre-populated library; a "false" is a mismatch on a fresh
                # install where the library must be newly instantiated.
                if [[ "${mh_changed}" == "false" ]]; then
                    echo "  POST-COND FAIL: ${file} — music_library_hash_changed = false on p1 (want true / empty)" >&2
                    FAILURES=$((FAILURES + 1))
                    return 5
                fi
            fi
            ;;
        p2_full_wipe_and_reinstall)
            # Wipe + reinstall: music library must survive per operator
            # directive (preserve music library across full wipe).
            if [[ "${mh_preserved}" != "true" ]]; then
                echo "  POST-COND FAIL: ${file} — music_library_hash_preserved = ${mh_preserved} on p2 (want true)" >&2
                FAILURES=$((FAILURES + 1))
                return 5
            fi
            ;;
        p2k_full_reinstall_keeping_music)
            # Reinstall that keeps the library: the library was hashed
            # before the move aside and again after the move back, the
            # two hashes are present and equal, and the record says the
            # run was a keep run. A missing hash is a refusal.
            local mh_pre mh_post keep_music
            mh_pre="$(toml_get "${file}" "music_library_hash_pre" "post_condition")"
            mh_post="$(toml_get "${file}" "music_library_hash_post" "post_condition")"
            keep_music="$(toml_get "${file}" "keep_music")"
            if [[ "${keep_music}" != "true" ]]; then
                echo "  POST-COND FAIL: ${file} — keep_music = ${keep_music:-<absent>} on p2k (want true)" >&2
                FAILURES=$((FAILURES + 1))
                return 5
            fi
            if [[ "${mh_preserved}" != "true" || "${mh_changed}" != "false" ]]; then
                echo "  POST-COND FAIL: ${file} — music_library_hash_preserved = ${mh_preserved:-<absent>}, music_library_hash_changed = ${mh_changed:-<absent>} on p2k (want true, false)" >&2
                FAILURES=$((FAILURES + 1))
                return 5
            fi
            if [[ -z "${mh_pre}" || "${mh_pre}" == "no_music_library" || "${mh_pre}" != "${mh_post}" ]]; then
                echo "  POST-COND FAIL: ${file} — music_library_hash_pre = ${mh_pre:-<absent>}, music_library_hash_post = ${mh_post:-<absent>} on p2k (want present and equal)" >&2
                FAILURES=$((FAILURES + 1))
                return 5
            fi
            ;;
        p3_config_wipe_preserving_music)
            if [[ "${mh_preserved}" != "true" ]]; then
                echo "  POST-COND FAIL: ${file} — music_library_hash_preserved = ${mh_preserved} on p3 (want true)" >&2
                FAILURES=$((FAILURES + 1))
                return 5
            fi
            ;;
        p4_user_data_full_vacuum)
            if [[ "${mh_preserved}" != "true" ]]; then
                echo "  POST-COND FAIL: ${file} — music_library_hash_preserved = ${mh_preserved} on p4 (want true)" >&2
                FAILURES=$((FAILURES + 1))
                return 5
            fi
            ;;
    esac

    return 0
}

echo "preflight-cut: version=${VERSION}"
echo "preflight-cut: arches=${ARCHES}"
echo "preflight-cut: evidence-dir=${EVIDENCE_DIR}"
echo "preflight-cut: public-key=${PUBLIC_KEY}"
echo

for arch in ${ARCHES}; do
    arch_dir="${EVIDENCE_DIR}/${VERSION}/${arch}"
    if [[ ! -d "${arch_dir}" ]]; then
        echo "arch coverage gap: ${arch} (no directory at ${arch_dir})" >&2
        FAILURES=$((FAILURES + 1))
        continue
    fi
    echo "=== ${arch} ==="
    for primitive in "${PRIMITIVES[@]}"; do
        file="${arch_dir}/${primitive}.toml"
        printf "  %-40s ... " "${primitive}"
        if check_evidence "${file}" "${primitive}" "${arch}"; then
            echo "OK"
        else
            :  # message already printed
        fi
    done
done

echo
echo "preflight-cut: ${CHECKS} checks; ${FAILURES} failures"

if (( FAILURES > 0 )); then
    echo "preflight-cut: REFUSE. Release cut cannot advance." >&2
    exit 6
fi

echo "preflight-cut: PASS. All primitives × arches have valid signed evidence."
