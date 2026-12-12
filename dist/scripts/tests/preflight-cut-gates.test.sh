#!/usr/bin/env bash
# preflight-cut-gates.test.sh — what the release-cut preflight gates on.
#
# The preflight reads the signed evidence evo-install.sh writes. It gates
# on the service being active, on admitted equal to expected (expected at
# least one) and on catalogue_source = configured. It does not gate on
# admission_failures or subject_not_declared: those two were counters the
# installer read from a journal level it could not see, and they stayed at
# zero whatever happened. subject_not_declared is now recorded as the string
# "unmeasured", which a numeric gate cannot read.
#
# Evidence is signed with a throwaway key and run through the real script.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
PREFLIGHT="$REPO_ROOT/dist/release/preflight-cut.sh"
ARCH="x86_64-unknown-linux-gnu"
VERSION="9.9.9"

PASS=0
FAIL=0
pass() { echo "PASS  $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }

if ! command -v openssl >/dev/null 2>&1; then echo "SKIP  openssl is not installed"; exit 0; fi

WORK="$(mktemp -d)"
cleanup() { rm -rf "${WORK:?}"; }
trap cleanup EXIT

KEY="$WORK/key.pem"
PUB="$WORK/pub.pem"
openssl genpkey -algorithm ed25519 -out "$KEY" >/dev/null 2>&1
openssl pkey -in "$KEY" -pubout -out "$PUB" >/dev/null 2>&1

PRIMS=(p1_full_initial_setup p2_full_wipe_and_reinstall p3_config_wipe_preserving_music p4_user_data_full_vacuum)

# write_evidence <dir> <primitive> <post_condition overrides: key=value ...>
write_evidence() {
    local dir="$1" prim="$2"; shift 2
    local admitted=27 expected=27 failures=0 notdecl='"unmeasured"' cat='configured' active=true kv
    for kv in "$@"; do
        case "$kv" in
            admitted=*) admitted="${kv#*=}" ;;
            expected=*) expected="${kv#*=}" ;;
            failures=*) failures="${kv#*=}" ;;
            notdecl=*)  notdecl="${kv#*=}" ;;
            catalogue=*) cat="${kv#*=}" ;;
            active=*)   active="${kv#*=}" ;;
        esac
    done
    mkdir -p "$dir"
    {
        echo 'schema_version = 1'
        echo "primitive = \"$prim\""
        echo "architecture = \"$ARCH\""
        echo "ran_at_utc = \"$(date -u +%Y-%m-%dT%H:%M:%SZ)\""
        echo ''
        echo '[post_condition]'
        echo "service_active = $active"
        [[ "$admitted" != "-" ]] && echo "plugins_admitted_count = $admitted"
        [[ "$expected" != "-" ]] && echo "plugins_expected_count = $expected"
        echo "admission_failures = $failures"
        echo "subject_not_declared = $notdecl"
        [[ "$cat" != "-" ]] && echo "catalogue_source = \"$cat\""
        echo 'music_library_hash_preserved = true'
        echo 'music_library_hash_changed = true'
        echo ''
    } > "$dir/$prim.toml"
    openssl pkeyutl -sign -inkey "$KEY" -rawin -in "$dir/$prim.toml" -out "$WORK/sig.bin"
    {
        echo '[signature]'
        echo 'key_id = "evo-acceptance-signing"'
        echo "ed25519_b64 = \"$(base64 -w0 < "$WORK/sig.bin")\""
    } >> "$dir/$prim.toml"
}

# run_case <name> <expect rc> <overrides for p3 only...>
run_case() {
    local name="$1" want="$2"; shift 2
    local ev="$WORK/ev-$RANDOM" arch_dir prim rc=0 out
    arch_dir="$ev/$VERSION/$ARCH"
    for prim in "${PRIMS[@]}"; do
        if [[ "$prim" == "p3_config_wipe_preserving_music" ]]; then
            write_evidence "$arch_dir" "$prim" "$@"
        else
            write_evidence "$arch_dir" "$prim"
        fi
    done
    out="$(bash "$PREFLIGHT" --version "$VERSION" --arches "$ARCH" --evidence-dir "$ev" --public-key "$PUB" 2>&1)" || rc=$?
    if [[ "$rc" -eq "$want" ]]; then
        pass "$name (exit $rc)"
    else
        fail "$name: expected exit $want, got $rc: $(tail -4 <<<"$out")"
    fi
    LAST_OUT="$out"
}

run_case "healthy evidence: 27 of 27 admitted, configured catalogue" 0
run_case "admission_failures = 5 is not gated" 0 failures=5
run_case "subject_not_declared = 7 is not gated" 0 notdecl=7
run_case "subject_not_declared = \"unmeasured\" is accepted" 0 'notdecl="unmeasured"'
run_case "admitted 26 of 27 → refused" 6 admitted=26
if grep -q 'plugins_admitted_count = 26, plugins_expected_count = 27 (want equal)' <<<"$LAST_OUT"; then
    pass "the refusal names admitted and expected"
else
    fail "refusal text: $LAST_OUT"
fi
run_case "admitted 28 of 27 → refused (equal, not at-least)" 6 admitted=28
run_case "expected 0 of 0 → refused" 6 admitted=0 expected=0
run_case "plugins_expected_count absent → refused" 6 expected=-
run_case "plugins_admitted_count absent → refused" 6 admitted=-
run_case "catalogue_source = lkg → refused" 6 catalogue=lkg
run_case "catalogue_source = builtin → refused" 6 catalogue=builtin
run_case "catalogue_source = unknown → refused" 6 catalogue=unknown
run_case "catalogue_source absent → refused" 6 catalogue=-
run_case "service inactive → refused" 6 active=false

# A record edited after it was signed is refused on its signature, whatever
# its counts say. (This path used to abort the preflight outright: a RETURN
# trap left armed in verify_signature fired in a later function under set -u.)
EV="$WORK/ev-tamper"
for prim in "${PRIMS[@]}"; do write_evidence "$EV/$VERSION/$ARCH" "$prim"; done
sed -i 's/^catalogue_source = "configured"/catalogue_source = "configured" /; s/^plugins_admitted_count = 27/plugins_admitted_count = 26/' \
    "$EV/$VERSION/$ARCH/p2_full_wipe_and_reinstall.toml"
rc=0; out="$(bash "$PREFLIGHT" --version "$VERSION" --arches "$ARCH" --evidence-dir "$EV" --public-key "$PUB" 2>&1)" || rc=$?
if [[ "$rc" -eq 6 ]] && grep -q 'BAD SIGNATURE' <<<"$out"; then
    pass "evidence edited after signing is refused as BAD SIGNATURE"
else
    fail "tampered evidence: rc=$rc: $(tail -4 <<<"$out")"
fi

# The gate no longer reads the two blind counters.
if ! grep -vE '^[[:space:]]*#' "$PREFLIGHT" | grep -qE 'toml_get[^)]*"(admission_failures|subject_not_declared)"'; then
    pass "preflight-cut.sh reads neither admission_failures nor subject_not_declared"
else
    fail "preflight-cut.sh still reads a blind counter"
fi

echo "summary: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
