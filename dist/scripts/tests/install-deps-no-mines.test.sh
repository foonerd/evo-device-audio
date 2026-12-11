#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# install-deps-no-mines.test.sh — a plugin never needs a host package it does
# not declare, and every declared package is one the installer brings.
#
# docs/INSTALL-DEPS-NO-MINES.md is the rule: every host dependency the
# distribution needs is installed by the installer, unless it is shipped
# in-tree as our code. This test makes the rule fail here, offline, instead
# of on a device that happens to lack a package. It reads only the
# repository and runs the installer's own functions, taken from
# dist/scripts/evo-install.sh as they stand:
#
#   1. every plugin's privileges.yaml is consistent: has_os_dependencies is
#      true exactly when something is declared;
#   2. every declared required_binary has a package mapping in the installer
#      (an unmapped binary stops the install with exit 5 on a real device);
#   3. every host binary a plugin's shipped code runs, by a literal name or an
#      absolute path, is declared by that plugin, or is one Debian puts in
#      every base system, or is our own wrapper or helper in this tree;
#   4. every host daemon a plugin talks to over the system bus (the Bluetooth
#      stack, Avahi, NetworkManager) is declared by that plugin, as a binary
#      that names its package and, where the unit starts on every host, the
#      unit itself;
#   5. the installer's own package step, run on a host that has none of the
#      packages, asks apt for the package of every declared binary of every
#      plugin in the tree, shipped or staged, and finishes;
#   6. the installer's own tools: a host that lacks one is given its package
#      before anything is touched, and the installer stops, naming the tool,
#      only when the package cannot be installed.
#
# What it cannot see: a program run through a name held in a variable, and the
# programs our shell wrappers run (those are declared on the plugin that owns
# the wrapper). The root helper of the updater is read as part of that plugin.
#
# Needs python3 (3.11 or newer). REPO_UNDER_TEST points it at another tree,
# which is how a base commit is shown RED.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="${REPO_UNDER_TEST:-$(cd "$SCRIPT_DIR/../../.." && pwd)}"
INSTALLER="$REPO_ROOT/dist/scripts/evo-install.sh"
PLUGINS_DIR="$REPO_ROOT/plugins"
LIST="$REPO_ROOT/dist/scripts/lib/oop-plugins.sh"

PASS=0
FAIL=0
ok()  { echo "PASS  $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $1"; FAIL=$((FAIL + 1)); }

# The installer's own functions, verbatim.
fn_src=""
for fn in debian_package_for_binary extract_required_binaries \
          extract_has_os_dependencies extract_required_system_services \
          ensure_system_packages need_tool; do
    body="$(sed -n "/^${fn}() {/,/^}/p" "$INSTALLER")"
    if [[ -z "$body" ]]; then
        echo "FAIL  installer function ${fn} not found in ${INSTALLER}"
        exit 1
    fi
    fn_src+="${body}"$'\n'
done
eval "$fn_src"

plugin_dirs=()
for d in "$PLUGINS_DIR"/*/; do
    [[ -f "${d}privileges.yaml" ]] && plugin_dirs+=("${d%/}")
done

# ---- 1 + 2: the record is consistent, every declared binary is mapped
for d in "${plugin_dirs[@]}"; do
    id="$(basename "$d")"
    y="$d/privileges.yaml"
    has="$(extract_has_os_dependencies "$y")"
    bins="$(extract_required_binaries "$y")"
    svcs="$(extract_required_system_services "$y")"
    mods="$(awk '/^required_kernel_modules:/{b=1;next} b&&/^[a-z_][a-z_0-9]*:/{b=0} b&&/^[[:space:]]*-[[:space:]]/{print}' "$y")"
    declared=false
    [[ -n "$bins$svcs$mods" ]] && declared=true
    if [[ "$has" == "$declared" ]]; then
        ok "$id: has_os_dependencies=$has matches what the record declares"
    else
        bad "$id: has_os_dependencies is '$has' but the record's required_* lists are $([[ $declared == true ]] && echo non-empty || echo empty)"
    fi
    unmapped=""
    while IFS= read -r b; do
        [[ -n "$b" ]] || continue
        [[ -n "$(debian_package_for_binary "$b")" ]] || unmapped+="$b "
    done <<<"$bins"
    if [[ -z "$unmapped" ]]; then
        ok "$id: every declared binary has an installer package mapping"
    else
        bad "$id: declared binaries with no mapping in evo-install.sh (the install stops with exit 5): $unmapped"
    fi
done

# ---- 3 + 4: what the shipped code runs, and what it talks to, is declared
scan_out="$(python3 -I - "$REPO_ROOT" <<'PYEOF'
import collections, pathlib, re, sys

root = pathlib.Path(sys.argv[1])
plugins = root / "plugins"

# Debian puts these in every base system (coreutils and util-linux are
# Essential: yes), so no plugin has to declare them.
ESSENTIAL = {"sync", "id", "install", "mount", "umount"}

# A name a plugin runs that is ours, built or shipped from this tree.
in_tree = set()
for pat in ("dist/bin/*", "plugins/*/dist/bin/*"):
    in_tree |= {p.name for p in root.glob(pat) if p.is_file()}
for p in root.glob("crates/*/src/bin/*.rs"):
    in_tree.add(p.stem)

# A daemon reached over the system bus: bus name -> (binary that names its
# package, unit that starts on every host or None).
BUS = {
    "org.bluez": ("bluetoothctl", None),
    "org.freedesktop.Avahi": ("avahi-daemon", "avahi-daemon.service"),
    "org.freedesktop.NetworkManager": ("nmcli", "NetworkManager.service"),
}

# The root helper the updater plugin starts is its own crate; what it runs is
# the updater's host dependency.
HELPERS = {"org.evoframework.system.updater": ("crates/evo-apply-update/src",)}

CMD = re.compile(r'Command::new\(\s*"([^"]+)"')
ABS = re.compile(r'"(/(?:usr/(?:local/)?)?(?:s?bin)/[A-Za-z0-9._+-]+)"')


def strip_tests(text):
    out, i = [], 0
    pat = re.compile(r'#\[cfg\(test\)\]\s*(?:pub(?:\([a-z]+\))?\s+)?mod\s+\w+\s*\{')
    while True:
        m = pat.search(text, i)
        if not m:
            out.append(text[i:])
            break
        out.append(text[i:m.start()])
        depth, j = 1, m.end()
        while j < len(text) and depth:
            depth += {"{": 1, "}": -1}.get(text[j], 0)
            j += 1
        i = j
    return "".join(out)


def declared_names(y):
    names, services, mods, mode = set(), set(), set(), None
    for line in y.read_text().splitlines():
        if re.match(r"^required_binaries:", line):
            mode = "b"
        elif re.match(r"^required_system_services:", line):
            mode = "s"
        elif re.match(r"^required_kernel_modules:", line):
            mode = "m"
        elif re.match(r"^[a-z_][a-z_0-9]*:", line):
            mode = None
        elif mode == "b":
            m = re.match(r"^\s*-\s*name:\s*(\S+)", line)
            if m:
                names.add(m.group(1))
        elif mode == "s":
            m = re.match(r"^\s*-\s+[\"']?([^\s\"']+)", line)
            if m:
                services.add(m.group(1))
    return names, services


for p in sorted(plugins.iterdir()):
    y = p / "privileges.yaml"
    if not y.is_file():
        continue
    names, services = declared_names(y)
    seen = collections.defaultdict(set)
    sources = list((p / "src").rglob("*.rs"))
    # Code that runs on a plugin's behalf and is not in its crate.
    for extra in HELPERS.get(p.name, ()):
        sources += list((root / extra).rglob("*.rs"))
    for f in sources:
        if f.name == "tests.rs" or "tests" in f.parts:
            continue
        text = re.sub(r"(?m)^\s*//.*$", "", strip_tests(f.read_text()))
        for m in CMD.finditer(text):
            seen[m.group(1).rsplit("/", 1)[-1]].add(f.name)
        for m in ABS.finditer(text):
            seen[m.group(1).rsplit("/", 1)[-1]].add(f.name)
        for bus in BUS:
            if bus in text:
                seen["@" + bus].add(f.name)
    for name, files in sorted(seen.items()):
        if name.startswith("@"):
            binary, unit = BUS[name[1:]]
            if binary not in names:
                print(f"BUS {p.name} talks to {name[1:]} but does not declare required_binary {binary}")
            if unit and unit not in services:
                print(f"BUS {p.name} talks to {name[1:]} but does not declare required_system_services {unit}")
            continue
        if name in names or name in ESSENTIAL:
            continue
        if name in in_tree:
            continue
        print(f"BIN {p.name} runs {name} ({', '.join(sorted(files))}) and does not declare it")
PYEOF
)"
if [[ -z "$scan_out" ]]; then
    ok "every host binary and bus daemon a plugin's shipped code uses is declared, essential, or in-tree"
else
    while IFS= read -r line; do bad "$line"; done <<<"$scan_out"
fi

# ---- 5: the installer's package step on a host that has nothing
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fakebin="$work/bin"
mkdir -p "$fakebin"
: >"$work/apt-install.log"

# A host with no package installed: dpkg -s fails, apt-get records what it is
# asked for, systemctl accepts, and every declared binary is on PATH (what the
# real apt would have placed).
cat >"$fakebin/dpkg" <<'EOF'
#!/usr/bin/env bash
exit 1
EOF
cat >"$fakebin/apt-get" <<EOF
#!/usr/bin/env bash
if [[ "\$*" == *install* ]]; then
    for a in "\$@"; do
        case "\$a" in -*|install|update) ;; *) echo "\$a" >>"$work/apt-install.log" ;; esac
    done
fi
exit 0
EOF
cat >"$fakebin/systemctl" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$fakebin"/*

# shellcheck source=../lib/oop-plugins.sh
source "$LIST"
shipped_ids="$(for e in "${OOP_PLUGINS[@]}"; do echo "${e%%:*}"; done)"
staged_ids="$(for e in "${OOP_PLUGINS_STAGED[@]+"${OOP_PLUGINS_STAGED[@]}"}"; do [[ -n "$e" ]] && echo "${e%%:*}"; done)"

make_stage() { # <ids...>
    local stage="$work/stage.$1"; shift
    rm -rf "$stage"; mkdir -p "$stage/plugins"
    local id
    for id in "$@"; do
        mkdir -p "$stage/plugins/$id"
        : >"$stage/plugins/$id/manifest.toml"
        cp "$PLUGINS_DIR/$id/privileges.yaml" "$stage/plugins/$id/privileges.yaml"
        local b
        while IFS= read -r b; do
            [[ -n "$b" ]] || continue
            [[ "$(debian_package_for_binary "$b")" == PLUGIN_PROVIDED ]] && continue
            [[ -n "$(debian_package_for_binary "$b")" ]] || continue
            [[ -e "$fakebin/$b" ]] || { printf '#!/bin/sh\nexit 0\n' >"$fakebin/$b"; chmod +x "$fakebin/$b"; }
        done < <(extract_required_binaries "$PLUGINS_DIR/$id/privileges.yaml")
    done
    echo "$stage"
}

run_step() { # <stage> -> sets STEP_RC, packages in apt-install.log
    : >"$work/apt-install.log"
    STEP_RC=0
    ( STAGE_DIR="$1" PATH="$fakebin:$PATH" ensure_system_packages >"$work/step.out" 2>&1 ) || STEP_RC=$?
}

# shellcheck disable=SC2086
shipped_stage="$(make_stage shipped $shipped_ids)"
run_step "$shipped_stage"
if (( STEP_RC == 0 )); then
    ok "installer package step finishes on a host with none of the packages (shipped plugins)"
else
    bad "installer package step stops with exit $STEP_RC on the shipped plugins: $(grep -m1 FAIL "$work/step.out" || tail -1 "$work/step.out")"
fi

# shellcheck disable=SC2086
all_stage="$(make_stage all $shipped_ids $staged_ids)"
run_step "$all_stage"
if (( STEP_RC != 0 )); then
    bad "installer package step stops with exit $STEP_RC with the staged plugins added: $(grep -m1 FAIL "$work/step.out" || tail -1 "$work/step.out")"
else
    ok "installer package step finishes with the staged plugins added"
    asked="$(sort -u "$work/apt-install.log")"
    missing=""
    for d in "${plugin_dirs[@]}"; do
        while IFS= read -r b; do
            [[ -n "$b" ]] || continue
            pkg="$(debian_package_for_binary "$b")"
            [[ -z "$pkg" || "$pkg" == PLUGIN_PROVIDED ]] && continue
            grep -qxF "$pkg" <<<"$asked" || missing+="$(basename "$d"):$b->$pkg "
        done < <(extract_required_binaries "$d/privileges.yaml")
    done
    if [[ -z "$missing" ]]; then
        ok "apt is asked for the package of every declared binary of every plugin in the tree"
    else
        bad "declared binaries whose package apt is never asked for: $missing"
    fi
fi

# The packages a minimal host lacked.
for pkg in bluez avahi-daemon psmisc systemd procps kmod; do
    if grep -qxF "$pkg" "$work/apt-install.log"; then
        ok "apt is asked for ${pkg}"
    else
        bad "apt is never asked for ${pkg}"
    fi
done

# ---- 6: the installer's own tools
tooldir="$work/tools"
mkdir -p "$tooldir"
cat >"$tooldir/apt-get" <<STUB
#!/bin/bash
echo "\$*" >>"$work/tool-apt.log"
if [[ "\$*" == *install*openssl* && -z "\${APT_FAIL:-}" ]]; then
    printf '#!/bin/sh\nexit 0\n' >"$tooldir/openssl"
    chmod +x "$tooldir/openssl"
fi
exit 0
STUB
chmod +x "$tooldir/apt-get"
: >"$work/tool-apt.log"
rc=0
out="$(PATH="$tooldir" need_tool openssl 2>&1)" || rc=$?
if (( rc == 0 )) && grep -q "install -y -qq openssl" "$work/tool-apt.log"; then
    ok "a host without openssl is given the package, and the installer goes on"
else
    bad "a missing installer tool is not installed (rc=$rc): $out"
fi
rm -f "$tooldir/openssl"
: >"$work/tool-apt.log"
rc=0
out="$(APT_FAIL=1 PATH="$tooldir" need_tool openssl 2>&1)" || rc=$?
if (( rc == 1 )) && [[ "$out" == *"required tool missing: openssl"* ]]; then
    ok "when the package cannot be installed the installer stops and names the tool"
else
    bad "a tool that cannot be installed does not stop the installer (rc=$rc): $out"
fi
# Every tool the preflight asks for has a package named beside it, so none
# can be refused for want of a name.
unnamed=""
for tool in $(sed -n 's/^need_tool \([a-z0-9]*\)$/\1/p' "$INSTALLER"); do
    sed -n '/^need_tool() {/,/^}/p' "$INSTALLER" | grep -qE "(^|[|[:space:]])${tool}(\||\))" || unnamed+="$tool "
done
if [[ -z "$unnamed" ]]; then
    ok "every tool the installer's preflight requires has a package named beside it"
else
    bad "preflight tools with no package named: $unnamed"
fi

# ---- 7: the updater's table is the installer's table
# The updater helper refuses an apply whose bundle needs a program the host lacks,
# and names the package from its own table (crates/evo-apply-update/src/packages.rs).
# That table must give, for every program a plugin declares, the package the installer
# brings, and must not give any other package for a program the installer knows.
PKG_RS="$REPO_ROOT/crates/evo-apply-update/src/packages.rs"
if [[ -f "$PKG_RS" ]]; then
    table="$(python3 -I - "$PKG_RS" <<'PYEOF'
import re, sys
text = open(sys.argv[1]).read()
body = text[text.index("pub const BINARY_PACKAGES"):]
body = body[:body.index("];")]
for m in re.finditer(r'\("([^"]+)",\s*"([^"]+)"\)', body):
    print(m.group(1), m.group(2))
PYEOF
)"
    differ=""
    while read -r b p; do
        [[ -n "$b" ]] || continue
        [[ "$(debian_package_for_binary "$b")" == "$p" ]] || differ+="$b(${p}!=$(debian_package_for_binary "$b")) "
    done <<<"$table"
    uncovered=""
    for d in "${plugin_dirs[@]}"; do
        while IFS= read -r b; do
            [[ -n "$b" && "$b" != evo-* ]] || continue
            grep -qE "^${b//./\\.} " <<<"$table" || uncovered+="$(basename "$d"):$b "
        done < <(extract_required_binaries "$d/privileges.yaml")
    done
    if [[ -z "$differ" && -z "$uncovered" ]]; then
        ok "the updater's program-to-package table agrees with the installer's, and covers every declared program"
    else
        bad "the updater's table differs from the installer's: ${differ}| declared programs the updater cannot name: ${uncovered}"
    fi
else
    bad "the updater helper has no package table at crates/evo-apply-update/src/packages.rs"
fi

echo
echo "install-deps-no-mines: ${PASS} passed, ${FAIL} failed"
[[ $FAIL -eq 0 ]]
