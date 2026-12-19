#!/usr/bin/env bash
# compose-staged-tree.test.sh — compose must ship every path the installer
# exits on, and must refuse to package a tree that lacks one.
#
# The published v0.1.13.5 tarballs came from compose and lacked seven paths
# (the AP-vif NetworkManager drop-in, install-updater.sh, the two updater
# helper binaries, the updater unit and its two config files). This test
# runs the real compose script against a fake artefacts repo shaped like the
# piece slots, with a frozen dist piece that predates those paths, and pins:
#   - the composed tarball carries all seven, the helpers executable;
#   - a steward slot without a helper binary stops compose (exit 3);
#   - a UI shell without index.html, a kiosk piece without its installer,
#     and a runtime without its unit template each stop compose;
#   - a stopped compose leaves no tarball behind.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
COMPOSE="${REPO_ROOT}/scripts/release/compose-distribution-from-pieces.sh"
STAGER="${REPO_ROOT}/scripts/release/stage-audio-dist-tree.sh"
TARGET="x86_64-unknown-linux-gnu"

PASS=0
FAIL=0
pass() { echo "PASS  $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }

if ! command -v openssl >/dev/null 2>&1; then
    echo "SKIP  openssl is not installed"
    exit 0
fi

WORK="$(mktemp -d)"
cleanup() { rm -rf "${WORK:?}"; }
trap cleanup EXIT

# shellcheck source=../lib/oop-plugins.sh
source "${REPO_ROOT}/dist/scripts/lib/oop-plugins.sh"
CUT_VER="$(tr -d ' \t\r\n' < "${REPO_ROOT}/CUT_VERSION")"

KEY="$WORK/key.pem"
openssl genpkey -algorithm ed25519 -out "$KEY" >/dev/null 2>&1

PINS="$WORK/pins.toml"
cat > "$PINS" <<'EOF'
[pins]
evo-device-audio = "1.0.0"
evo-ui-shell = "1.0.0"
evo-ui-runtime = "1.0.0"
evo-kiosk = "1.0.0"
evo-device-boot = "1.0.0"
evo-device-audio-dist = "1.0.0"
EOF

# A frozen dist piece: today's stage, minus what the frozen v0.1.13.5 piece
# never carried. The overlay must put those back.
PIECE_SRC="$WORK/piece-src/tree"
mkdir -p "$PIECE_SRC"
bash "$STAGER" --repo-root "$REPO_ROOT" --out-dir "$PIECE_SRC" >/dev/null 2>&1
rm -f "${PIECE_SRC:?}/dist/networkmanager.conf.d/evo-ap-vif.conf"
rm -f "${PIECE_SRC:?}/dist/scripts/install-updater.sh"
rm -f "${PIECE_SRC:?}/dist/systemd/evo-apply-update@.service"
rm -rf "${PIECE_SRC:?}/dist/etc-updater"

# One full artefacts repo. Each case copies it and breaks one thing.
ART="$WORK/art"
mkdir -p "$ART/bundles/evo-device-audio-dist/1.0.0"
tar -C "$WORK/piece-src" -czf "$ART/bundles/evo-device-audio-dist/1.0.0/tree.tar.gz" tree

slot="$ART/binaries/evo-device-audio/1.0.0/$TARGET"
mkdir -p "$slot"
for b in evo-device-audio evo-apply-update evo-apply-update-worker; do
    printf '#!/bin/sh\nexit 0\n' > "$slot/$b"
done

for entry in "${OOP_PLUGINS[@]}"; do
    IFS=':' read -r p_name _ _ _ <<< "$entry"
    d="$WORK/plug/$p_name"
    mkdir -p "$d/pkg" "$ART/bundles/$p_name/$TARGET"
    printf '[plugin]\nname = "%s"\nversion = "0.1.0"\n' "$p_name" > "$d/pkg/manifest.toml"
    printf 'program of %s\n' "$p_name" > "$d/pkg/plugin.bin"
    printf 'sig\n' > "$d/pkg/manifest.sig"
    tar -C "$d" -czf "$ART/bundles/$p_name/$TARGET/$p_name-$CUT_VER-$TARGET.tar.gz" pkg
done

mkdir -p "$WORK/shell/tree"
printf '<html></html>\n' > "$WORK/shell/tree/index.html"
mkdir -p "$ART/bundles/evo-ui-shell/1.0.0"
tar -C "$WORK/shell" -czf "$ART/bundles/evo-ui-shell/1.0.0/tree.tar.gz" tree

rt="$ART/binaries/evo-ui-runtime/1.0.0/$TARGET"
mkdir -p "$rt"
printf '#!/bin/sh\nexit 0\n' > "$rt/evo-ui-runtime"
printf '[Service]\n' > "$rt/evo-ui.service.in"

mkdir -p "$WORK/boot/tree/scripts"
printf '#!/bin/sh\n' > "$WORK/boot/tree/scripts/install.sh"
mkdir -p "$ART/bundles/evo-device-boot/1.0.0"
tar -C "$WORK/boot" -czf "$ART/bundles/evo-device-boot/1.0.0/tree.tar.gz" tree

mkdir -p "$WORK/kiosk/tree/scripts/install" "$WORK/kiosk/tree/layer/binaries/$TARGET"
printf '#!/bin/sh\nexit 0\n' > "$WORK/kiosk/tree/scripts/install/install.sh"
chmod 0755 "$WORK/kiosk/tree/scripts/install/install.sh"
printf '#!/bin/sh\nexit 0\n' > "$WORK/kiosk/tree/layer/binaries/$TARGET/evo-kiosk-browser"
chmod 0755 "$WORK/kiosk/tree/layer/binaries/$TARGET/evo-kiosk-browser"
mkdir -p "$ART/bundles/evo-kiosk/1.0.0"
tar -C "$WORK/kiosk" -czf "$ART/bundles/evo-kiosk/1.0.0/tree.tar.gz" tree

compose() {
    local art="$1" out="$2"
    EVO_PLUGIN_SIGNING_KEY="$KEY" bash "$COMPOSE" \
        --target "$TARGET" --artefacts-repo "$art" --bundle-dir "$out" \
        --pins "$PINS" --cargo-version 0.0.0 2>&1
}

# Case 0: the full repo composes, and the tarball carries the seven paths.
OUT0="$WORK/out0"
rc=0; log0="$(compose "$ART" "$OUT0")" || rc=$?
if [[ "$rc" -eq 0 ]]; then
    pass "compose succeeds on a complete artefacts repo"
else
    fail "compose failed on a complete artefacts repo (rc=$rc): $log0"
fi
TGZ="$OUT0/evo-device-audio-$TARGET-0.0.0.tar.gz"
if [[ -f "$TGZ" ]]; then
    listing="$(tar -tzvf "$TGZ")"
    for p in \
        dist/networkmanager.conf.d/evo-ap-vif.conf \
        dist/scripts/install-updater.sh \
        bin/evo-apply-update \
        bin/evo-apply-update-worker \
        dist/systemd/evo-apply-update@.service \
        dist/etc-updater/allow.toml \
        dist/etc-updater/updater.toml \
        dist/scripts/check-staged-tree.sh \
        dist/scripts/lib/plugin-admission-verdict.sh; do
        if grep -qE " \./${p}\$" <<< "$listing"; then
            pass "composed tarball carries $p"
        else
            fail "composed tarball lacks $p"
        fi
    done
    for p in bin/evo-apply-update bin/evo-apply-update-worker dist/scripts/install-updater.sh; do
        if grep -E " \./${p}\$" <<< "$listing" | grep -q '^-rwx'; then
            pass "composed $p is executable"
        else
            fail "composed $p is not executable"
        fi
    done
    # The bundle manifest parses whole and names every plugin bundle the
    # tarball was composed from, with the hashes of what it carries.
    mkdir -p "$WORK/unpacked0"
    tar -xzf "$TGZ" -C "$WORK/unpacked0"
    if python3 - "$WORK/unpacked0" "$ART" "$TARGET" "$CUT_VER" "${#OOP_PLUGINS[@]}" <<'PY'
import hashlib, sys, tomllib
root, art, target, cut, count = sys.argv[1:6]
doc = tomllib.load(open(f"{root}/bundle-manifest.toml", "rb"))
assert doc["release"] == cut, doc["release"]
names = sorted(doc["plugins"])
assert len(names) == int(count) and all(doc["plugins"][n] is True for n in names)
assert sorted(doc["plugin_bundles"]) == names
for name, e in doc["plugin_bundles"].items():
    tgz = f"{art}/bundles/{name}/{target}/{name}-{cut}-{target}.tar.gz"
    assert e["sha256"] == hashlib.sha256(open(tgz, "rb").read()).hexdigest(), name
    placed = open(f"{root}/plugins/{name}/plugin.bin", "rb").read()
    assert e["plugin_bin_sha256"] == hashlib.sha256(placed).hexdigest(), name
    assert e["version"] == "0.1.0", name
PY
    then
        pass "the bundle manifest parses and names each plugin bundle with its hashes"
    else
        fail "the bundle manifest does not name each plugin bundle with its hashes"
    fi
else
    fail "no composed tarball at $TGZ"
fi

# Each case breaks one thing in a fresh copy and expects exit 3, a message
# naming the cause, and no tarball.
expect_stop() {
    local label="$1" needle="$2" art="$3" out="$4" rc=0 log
    log="$(compose "$art" "$out")" || rc=$?
    if [[ "$rc" -eq 3 && "$log" == *"$needle"* && ! -e "$out/evo-device-audio-$TARGET-0.0.0.tar.gz" ]]; then
        pass "$label: compose stops (exit 3), names it, packages nothing"
    else
        fail "$label: rc=$rc, tarball=$([[ -e "$out/evo-device-audio-$TARGET-0.0.0.tar.gz" ]] && echo present || echo absent); $log"
    fi
}

n=0
for helper in evo-apply-update evo-apply-update-worker; do
    n=$((n + 1))
    A="$WORK/art-h$n"; cp -a "$ART" "$A"
    rm "${A:?}/binaries/evo-device-audio/1.0.0/$TARGET/${helper:?}"
    expect_stop "steward slot without $helper" "$helper" "$A" "$WORK/out-h$n"
done

A="$WORK/art-ui"; cp -a "$ART" "$A"
mkdir -p "$WORK/shell2/tree"
printf 'x\n' > "$WORK/shell2/tree/other.js"
tar -C "$WORK/shell2" -czf "$A/bundles/evo-ui-shell/1.0.0/tree.tar.gz" tree
expect_stop "UI shell without index.html" "ui/index.html" "$A" "$WORK/out-ui"

A="$WORK/art-kiosk"; cp -a "$ART" "$A"
rm -r "${WORK:?}/kiosk/tree/scripts"
tar -C "$WORK/kiosk" -czf "$A/bundles/evo-kiosk/1.0.0/tree.tar.gz" tree
expect_stop "kiosk piece without its installer" "layers/evo-kiosk-eng/scripts/install/install.sh" "$A" "$WORK/out-kiosk"

A="$WORK/art-unit"; cp -a "$ART" "$A"
rm "${A:?}/binaries/evo-ui-runtime/1.0.0/$TARGET/evo-ui.service.in"
expect_stop "runtime slot without evo-ui.service.in" "evo-ui.service.in" "$A" "$WORK/out-unit"

# A flag that skips a step on a box does not get a short tree through.
A="$WORK/art-flag"; cp -a "$ART" "$A"
rm "${A:?}/binaries/evo-device-audio/1.0.0/$TARGET/evo-apply-update"
rc=0
EVO_INSTALL_UPDATER=0 EVO_INSTALL_NETWORK_AP_VIF_CONF=0 \
    compose "$A" "$WORK/out-flag" >/dev/null || rc=$?
if [[ "$rc" -eq 3 ]]; then
    pass "EVO_INSTALL_UPDATER=0 does not let a short slot through"
else
    fail "EVO_INSTALL_UPDATER=0 changed compose (rc=$rc)"
fi

echo "summary: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
