#!/usr/bin/env bash
# staged-tree-check.test.sh — the staged-tree check is the pin that keeps a
# bundle from wiping a box and then stopping.
#
# wipe-config removes /etc/evo before bootstrap.sh and install-updater.sh read
# the staged tree. A path they exit on that is absent from the bundle leaves
# the box down. The installer also counts a unit it did not place as "absent",
# which passes, so a tree without ui/index.html or the kiosk installer installs
# green. scripts/release/check-staged-tree.sh refuses all of those before the
# tarball is made. This file pins the check:
#   - a full tree passes, and removing any required path fails and names it;
#   - the paths absent from the v0.1.13.5 tarballs are each required;
#   - an empty file or a missing exec bit fails;
#   - the environment flags that skip a step on a box do not reach the check;
#   - every path the three installer scripts read from the staged tree is
#     either required or listed as soft, so a new reader cannot land silently;
#   - compose and build-bundle.sh call the check before they tar.
# Do not delete an assertion to make a short tree pass.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
CHECK="${REPO_ROOT}/scripts/release/check-staged-tree.sh"
TARGET="x86_64-unknown-linux-gnu"

PASS=0
FAIL=0
pass() { echo "PASS  $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }

WORK="$(mktemp -d)"
cleanup() { rm -rf "${WORK:?}"; }
trap cleanup EXIT

mapfile -t REQUIRED < <(bash "$CHECK" --print-required)
mapfile -t EXEC < <(bash "$CHECK" --print-exec)
mapfile -t SOFT < <(bash "$CHECK" --print-soft)
BROWSER="layers/evo-kiosk-eng/layer/binaries/${TARGET}/evo-kiosk-browser"

is_exec() {
    local p="$1" e
    for e in "${EXEC[@]}" "$BROWSER"; do [[ "$e" == "$p" ]] && return 0; done
    return 1
}

# A full tree: every required path, non-empty, executable where listed.
make_full_tree() {
    local root="$1" p
    mkdir -p "$root"
    for p in "${REQUIRED[@]}" "$BROWSER"; do
        mkdir -p "$root/$(dirname "$p")"
        printf 'x\n' > "$root/$p"
        if is_exec "$p"; then chmod 0755 "$root/$p"; else chmod 0644 "$root/$p"; fi
    done
}

run_check() {
    bash "$CHECK" --root "$1" --target "$TARGET" 2>&1
}

# Fresh copy of the full tree at a new path under WORK.
fresh() {
    local dest="$WORK/case-$1"
    cp -a "$FULL" "$dest"
    printf '%s' "$dest"
}

FULL="$WORK/full"
make_full_tree "$FULL"

if out="$(run_check "$FULL")"; then
    pass "a full tree passes"
else
    fail "a full tree was refused: $out"
fi

# The paths the published v0.1.13.5 tarballs lacked, plus the ones the
# installer reports as 'absent' and passes.
for p in \
    dist/networkmanager.conf.d/evo-ap-vif.conf \
    dist/scripts/install-updater.sh \
    bin/evo-apply-update \
    bin/evo-apply-update-worker \
    dist/systemd/evo-apply-update@.service \
    dist/etc-updater/allow.toml \
    dist/etc-updater/updater.toml \
    ui/index.html \
    layers/evo-kiosk-eng/scripts/install/install.sh \
    ui-runtime/evo-ui-runtime \
    ui-runtime/evo-ui.service.in; do
    found=0
    for r in "${REQUIRED[@]}"; do [[ "$r" == "$p" ]] && found=1; done
    if [[ "$found" -eq 1 ]]; then
        pass "required list names $p"
    else
        fail "required list does not name $p"
    fi
done

# Removing each required path (and the target's kiosk browser) fails the
# check, exits 1, and names the path.
n=0
for p in "${REQUIRED[@]}" "$BROWSER"; do
    n=$((n + 1))
    T="$(fresh "cut$n")"
    rm "${T:?}/${p:?}"
    rc=0; out="$(run_check "$T")" || rc=$?
    if [[ "$rc" -eq 1 && "$out" == *"MISSING $p "* ]]; then
        pass "absent $p is refused and named"
    else
        fail "absent $p: rc=$rc out=$out"
    fi
    rm -rf "${T:?}"
done

# An empty file is not a file the installer can use.
T="$(fresh empty)"
: > "$T/dist/etc-updater/allow.toml"
rc=0; out="$(run_check "$T")" || rc=$?
if [[ "$rc" -eq 1 && "$out" == *"EMPTY dist/etc-updater/allow.toml"* ]]; then
    pass "an empty required file is refused"
else
    fail "empty file: rc=$rc out=$out"
fi

# A binary without the exec bit is refused.
n=0
for p in "${EXEC[@]}" "$BROWSER"; do
    n=$((n + 1))
    T="$(fresh "noexec$n")"
    chmod 0644 "${T:?}/${p:?}"
    rc=0; out="$(run_check "$T")" || rc=$?
    if [[ "$rc" -eq 1 && "$out" == *"NOT EXECUTABLE $p "* ]]; then
        pass "non-executable $p is refused"
    else
        fail "non-executable $p: rc=$rc out=$out"
    fi
    rm -rf "${T:?}"
done

# The flags that skip a step on a box, or a layer in a local build, do not
# make a short tree shippable.
T="$(fresh flags)"
rm "${T:?}/dist/networkmanager.conf.d/evo-ap-vif.conf" "${T:?}/bin/evo-apply-update"
rc=0
out="$(EVO_INSTALL_NETWORK_AP_VIF_CONF=0 EVO_INSTALL_UPDATER=0 \
    EVO_BUNDLE_SKIP_UI_SHELL=1 EVO_BUNDLE_SKIP_KIOSK_LAYER=1 \
    bash "$CHECK" --root "$T" --target "$TARGET" 2>&1)" || rc=$?
if [[ "$rc" -eq 1 ]]; then
    pass "EVO_INSTALL_* / EVO_BUNDLE_SKIP_* flags do not change the result"
else
    fail "flags changed the result: rc=$rc"
fi
if ! grep -vE '^[[:space:]]*#' "$CHECK" | grep -qE 'EVO_INSTALL_|EVO_BUNDLE_SKIP'; then
    pass "the check reads no skip flag (named in comments only)"
else
    fail "the check reads a skip flag"
fi

# A nonexistent root is a usage error; an empty tree fails.
rc=0; bash "$CHECK" --root "$WORK/does-not-exist" >/dev/null 2>&1 || rc=$?
if [[ "$rc" -eq 2 ]]; then pass "a missing root is a usage error"; else fail "missing root rc=$rc"; fi
mkdir -p "$WORK/emptyroot"
rc=0; bash "$CHECK" --root "$WORK/emptyroot" >/dev/null 2>&1 || rc=$?
if [[ "$rc" -eq 1 ]]; then pass "an empty tree fails"; else fail "empty tree rc=$rc"; fi

# Drift pin. Every path the installer scripts read from the staged tree must
# be decided: required, or soft (a warning, a skip or a fallback).
normalise() {
    sed -E \
        -e 's#^\$\{?DIST_DIR\}?/\.\./plugins/#plugins/#' \
        -e 's#^\$\{?DIST_DIR\}?/#dist/#' \
        -e 's#^\$\{?BIN_DIR\}?/#bin/#' \
        -e 's#^\$\{?KIOSK_LAYER_DIR\}?/#layers/evo-kiosk-eng/#' \
        -e 's#^\$\{?BOOT_LAYER_DIR\}?/#layers/evo-device-boot/#' \
        -e 's#^\$\{?STAGE_DIR\}?/##'
}
decided() {
    local p="$1" e
    for e in "${REQUIRED[@]}" "${SOFT[@]}"; do [[ "$e" == "$p" ]] && return 0; done
    return 1
}
REFS="$WORK/refs.txt"
grep -hoE '\$\{?(DIST_DIR|BIN_DIR|KIOSK_LAYER_DIR|BOOT_LAYER_DIR|STAGE_DIR)\}?/(\.\./plugins/)?[A-Za-z0-9_@*-][A-Za-z0-9_./@*-]*' \
    "$REPO_ROOT/dist/scripts/bootstrap.sh" \
    "$REPO_ROOT/dist/scripts/install-updater.sh" \
    "$REPO_ROOT/dist/scripts/evo-install.sh" \
    | normalise | sort -u > "$REFS"
undecided=0
checked=0
while IFS= read -r ref; do
    # Directories, globs and trees are not file paths; the explicit lists
    # above carry the files inside them. The installer's own stage-root
    # reads (evo-install.sh) are in the same pin.
    case "$ref" in
        */|*/.|*'*'*|*binaries|dist/keys|ui|plugins|ui-runtime|bin|dist|layers) continue ;;
    esac
    checked=$((checked + 1))
    if ! decided "$ref"; then
        fail "installer reads $ref but check-staged-tree.sh neither requires it nor lists it as soft"
        undecided=$((undecided + 1))
    fi
done < "$REFS"
if [[ "$undecided" -eq 0 && "$checked" -gt 40 ]]; then
    pass "every installer-read path is decided ($checked checked)"
else
    fail "reader pin: $undecided undecided, $checked checked"
fi

# The files evo-install.sh reads straight from the stage root.
for p in bundle-manifest.toml bin/evo-device-audio ui-runtime/evo-ui-runtime \
    ui-runtime/evo-ui.service.in; do
    if grep -qF "\${STAGE_DIR}/$p" "$REPO_ROOT/dist/scripts/evo-install.sh" \
        && decided "$p"; then
        pass "evo-install.sh reads $p and the check decides it"
    else
        fail "evo-install.sh / check disagree about $p"
    fi
done

# Compose and build-bundle.sh call the check before they package.
for f in scripts/release/compose-distribution-from-pieces.sh dist/scripts/build-bundle.sh; do
    chk="$(grep -n 'check-staged-tree.sh' "$REPO_ROOT/$f" | head -1 | cut -d: -f1)"
    tarl="$(grep -nE '^[[:space:]]*tar( |$)' "$REPO_ROOT/$f" | tail -1 | cut -d: -f1)"
    if [[ -n "$chk" && -n "$tarl" && "$chk" -lt "$tarl" ]]; then
        pass "$f runs the staged-tree check before it tars"
    else
        fail "$f does not run the staged-tree check before it tars (check=$chk tar=$tarl)"
    fi
done

# The three packagers each carry the updater and NM paths.
for f in scripts/release/overlay-dist-install-surface.sh scripts/release/stage-audio-dist-tree.sh dist/scripts/build-bundle.sh; do
    for needle in install-updater.sh evo-apply-update@.service etc-updater evo-ap-vif.conf check-staged-tree.sh; do
        if grep -q "$needle" "$REPO_ROOT/$f"; then
            pass "$f carries $needle"
        else
            fail "$f does not carry $needle"
        fi
    done
done
for f in scripts/release/compose-distribution-from-pieces.sh dist/scripts/build-bundle.sh; do
    if grep -q 'evo-apply-update-worker' "$REPO_ROOT/$f"; then
        pass "$f installs the updater helper pair into bin/"
    else
        fail "$f does not install the updater helper pair"
    fi
done
if grep -q 'evo-apply-update-worker' "$REPO_ROOT/scripts/release/wait-for-piece-slots.sh" \
    && grep -q 'evo-apply-update-worker' "$REPO_ROOT/.github/workflows/publish-pieces.yml"; then
    pass "the piece workflow builds the helpers and the slot waiter requires them"
else
    fail "piece workflow or slot waiter does not carry the helpers"
fi

echo "summary: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
