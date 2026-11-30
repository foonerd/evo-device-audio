#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# deploy-package-step.test.sh — a redeploy brings the host packages the
# plugins declare, with the installer's own step, or stops naming what it could
# not bring.
#
# dist/scripts/deploy-distribution.sh used to enable the units the plugins
# declare and install no package: a box that lacked a package got a plugin
# refused at admission after the steward had been restarted. It now runs
# the installer's package step on the target before anything there moves.
# This test runs deploy's own host_packages_step, with `ssh` replaced by a
# function that carries each call out on this machine, and apt, dpkg and
# systemctl replaced by stand-ins, so that:
#
#   1. on a host with none of the packages, apt is asked for the package of
#      every program the shipped plugins declare, and the step finishes;
#   2. when apt cannot install, the step stops (non-zero) and names the failure;
#   3. a declared program the installer has no package for stops the step;
#   4. the scratch directory shipped to the target is removed afterwards;
#   5. the step runs before the steward is stopped, and the units-only loop
#      is gone; the functions it ships are the installer's, not a copy.
#
# REPO_UNDER_TEST points it at another tree, which is how a base commit is
# shown RED.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="${REPO_UNDER_TEST:-$(cd "$SCRIPT_DIR/../../.." && pwd)}"
DEPLOY="$REPO/dist/scripts/deploy-distribution.sh"
INSTALLER="$REPO/dist/scripts/evo-install.sh"

PASS=0
FAIL=0
ok()  { echo "PASS  $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $1"; FAIL=$((FAIL + 1)); }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# ---- the step as deploy has it
list_src="$(sed -n '/^PACKAGE_STEP_FUNCTIONS=(/,/^)/p' "$DEPLOY")"
fn_src="$(sed -n '/^host_packages_step() {$/,/^}$/p' "$DEPLOY")"
if [[ -z "$list_src" || -z "$fn_src" ]]; then
    bad "deploy-distribution.sh has no host_packages_step"
    echo
    echo "deploy-package-step: ${PASS} passed, ${FAIL} failed"
    exit 1
fi
ok "deploy-distribution.sh defines host_packages_step"

# ---- 5. where it runs, and what it ships
step_line="$(grep -n 'host_packages_step; then' "$DEPLOY" | head -1 | cut -d: -f1 || true)"
stop_line="$(grep -n 'systemctl stop evo' "$DEPLOY" | head -1 | cut -d: -f1 || true)"
build_line="$(grep -n '^echo "\[1/7\]' "$DEPLOY" | head -1 | cut -d: -f1 || true)"
if [[ -n "$step_line" && -n "$stop_line" && "$step_line" -lt "$stop_line" ]]; then
    ok "the package step runs before the steward is stopped"
else
    bad "the package step does not run before the steward is stopped (step ${step_line:-none}, stop ${stop_line:-none})"
fi
if [[ -n "$step_line" && ( -z "$build_line" || "$step_line" -lt "$build_line" ) ]]; then
    ok "the package step runs before the build, so a missing package costs no build"
else
    bad "the package step runs after the build"
fi
if grep -q 'UNITS_SEEN\|enable --now \${unit}' "$DEPLOY"; then
    bad "deploy still has a units-only enable loop"
else
    ok "deploy has no units-only enable loop"
fi
missing=""
for fn in $(grep -oE '^    [a-z_]+$' <<<"$list_src"); do
    [[ -n "$(sed -n "/^${fn}() {\$/,/^}\$/p" "$INSTALLER")" ]] || missing+="$fn "
done
if [[ -z "$missing" ]]; then
    ok "every function the step ships is the installer's own"
else
    bad "functions the step ships that the installer does not define: $missing"
fi
if grep -q 'debian_package_for_binary() {' "$DEPLOY"; then
    bad "deploy carries its own copy of the program-to-package map"
else
    ok "deploy carries no copy of the program-to-package map"
fi

# ---- the stand-ins
FAKE="$WORK/bin"; REMOTE="$WORK/remote"
mkdir -p "$FAKE" "$REMOTE"
cat >"$FAKE/dpkg" <<'EOF'
#!/usr/bin/env bash
exit 1
EOF
cat >"$FAKE/apt-get" <<EOF
#!/usr/bin/env bash
if [[ "\$*" == *install* ]]; then
    if [[ -n "\${APT_FAIL:-}" ]]; then exit 100; fi
    for a in "\$@"; do case "\$a" in -*|install|update) ;; *) echo "\$a" >>"$WORK/apt.log" ;; esac; done
fi
exit 0
EOF
cat >"$FAKE/systemctl" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$FAKE"/*

# `ssh TARGET COMMAND`: carried out here. sudo -n bash -s runs with the stand-ins first on PATH.
ssh() {
    while [[ "${1:-}" == -* ]]; do [[ "$1" == -o ]] && shift; shift; done
    shift
    case "$1" in
        "mktemp -d")        mktemp -d -p "$REMOTE" ;;
        "tar -C "*)         bash -c "$1" ;;
        "sudo -n bash -s")  env PATH="$FAKE:$PATH" APT_FAIL="${APT_FAIL:-}" bash -s ;;
        "rm -rf "*)         bash -c "$1" ;;
        *)                  echo "unexpected ssh: $1" >&2; return 99 ;;
    esac
}

eval "$list_src"
eval "$fn_src"
SSH_TARGET="lab@target"

run_step() { # <repo root for plugins>
    : >"$WORK/apt.log"
    REPO_ROOT="$1"
    SCRIPT_DIR="$REPO/dist/scripts"
    # shellcheck source=../lib/oop-plugins.sh
    source "$REPO/dist/scripts/lib/oop-plugins.sh"
    STEP_RC=0
    STEP_OUT="$(host_packages_step 2>&1)" || STEP_RC=$?
}
stub_binaries() { # every declared program is on PATH once apt has "installed" it
    local y b
    for y in "$1"/plugins/*/privileges.yaml; do
        while IFS= read -r b; do
            [[ -n "$b" ]] || continue
            [[ -e "$FAKE/$b" ]] || { printf '#!/bin/sh\nexit 0\n' >"$FAKE/$b"; chmod +x "$FAKE/$b"; }
        done < <(awk '/^required_binaries:/{f=1;next} f&&/^[a-z_][a-z_0-9]*:/{f=0} f&&/^[[:space:]]*-[[:space:]]*name:/{sub(/^[[:space:]]*-[[:space:]]*name:[[:space:]]*/,"");gsub(/[[:space:]]+$/,"");print}' "$y")
    done
}
stub_binaries "$REPO"

# ---- 1. a host with none of the packages
run_step "$REPO"
if (( STEP_RC == 0 )); then
    ok "on a host with none of the packages the step finishes"
else
    bad "the step stops (rc ${STEP_RC}) on a host with none of the packages: ${STEP_OUT}"
fi
asked="$(sort -u "$WORK/apt.log")"
for pkg in bluez psmisc avahi-daemon systemd samba nfs-common procps kmod; do
    if grep -qxF "$pkg" <<<"$asked"; then
        ok "apt is asked for ${pkg}"
    else
        bad "apt is never asked for ${pkg}"
    fi
done
# ---- 4. nothing left behind
if [[ -z "$(ls -A "$REMOTE")" ]]; then
    ok "the scratch directory on the target is removed"
else
    bad "the scratch directory is left on the target: $(ls "$REMOTE")"
fi

# ---- 2. apt cannot install
APT_FAIL=1 run_step "$REPO"
if (( STEP_RC != 0 )) && grep -q 'did not succeed' <<<"$STEP_OUT" && grep -q 'nothing else on the target has moved' <<<"$STEP_OUT"; then
    ok "when apt cannot install, the step stops and says nothing else has moved"
else
    bad "a failed install does not stop the step (rc ${STEP_RC}): ${STEP_OUT}"
fi
[[ -z "$(ls -A "$REMOTE")" ]] && ok "the scratch directory is removed after a failure too" || bad "the scratch directory is left after a failure"

# ---- 3. a program the installer has no package for
REPO2="$WORK/repo2"
mkdir -p "$REPO2/plugins"
cp -a "$REPO/plugins/." "$REPO2/plugins/" 2>/dev/null || true
python3 -I - "$REPO2/plugins/org.evoframework.system.power/privileges.yaml" <<'PYEOF'
import pathlib, sys
p = pathlib.Path(sys.argv[1]); t = p.read_text()
a = "required_binaries:\n"
assert a in t
p.write_text(t.replace(a, a + "  - name: frobnicate-r084\n    failure_mode: x\n", 1))
PYEOF
run_step "$REPO2"
if (( STEP_RC != 0 )) && grep -q "frobnicate-r084" <<<"$STEP_OUT"; then
    ok "a declared program the installer has no package for stops the step, named"
else
    bad "an unmapped declared program does not stop the step (rc ${STEP_RC}): ${STEP_OUT}"
fi

echo
echo "deploy-package-step: ${PASS} passed, ${FAIL} failed"
[[ $FAIL -eq 0 ]]
