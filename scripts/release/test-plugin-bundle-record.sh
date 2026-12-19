#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# test-plugin-bundle-record.sh — the bundle-manifest table for one plugin
# bundle, and the manifest the composer assembles from such tables.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
REC="$HERE/plugin-bundle-record.py"
W="$(mktemp -d)"; trap 'rm -rf "$W"' EXIT
PASS=0; FAIL=0
ok() { PASS=$((PASS+1)); echo "PASS  $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL  $1"; }

# mk NAME VERSION [TOP] [no-bin]: a plugin bundle tarball in $W.
mk() {
    local name="$1" version="$2" top="${3:-$1}" d
    d="$W/src-$RANDOM/$top"; mkdir -p "$d"
    printf '[plugin]\nname = "%s"\nversion = "%s"\n' "$name" "$version" > "$d/manifest.toml"
    [[ "${4:-}" == no-bin ]] || printf 'program of %s %s\n' "$name" "$version" > "$d/plugin.bin"
    printf 'sig' > "$d/manifest.sig"
    tar -C "$(dirname "$d")" -czf "$W/$name-$version.tar.gz" "$top"
    echo "$W/$name-$version.tar.gz"
}

A="$(mk org.evoframework.network 0.1.0)"
python3 "$REC" org.evoframework.network "$A" > "$W/a.toml"
python3 - "$W/a.toml" "$A" <<'PY' && ok "the table carries the bundle's version and both hashes" || bad "the table carries the bundle's version and both hashes"
import sys, tomllib, hashlib
doc = tomllib.load(open(sys.argv[1], "rb"))
assert list(doc) == ["plugin_bundles"], doc
e = doc["plugin_bundles"]["org.evoframework.network"]
assert e["version"] == "0.1.0"
assert e["sha256"] == hashlib.sha256(open(sys.argv[2], "rb").read()).hexdigest()
assert e["plugin_bin_sha256"] == hashlib.sha256(b"program of org.evoframework.network 0.1.0\n").hexdigest()
assert sorted(e) == ["plugin_bin_sha256", "sha256", "version"]
PY

T="$(mk org.evoframework.x 0.2.0 some-other-folder-name)"
python3 "$REC" org.evoframework.x "$T" | grep -q '^version = "0.2.0"$' \
    && ok "the tarball's top folder may have any name" || bad "the tarball's top folder may have any name"

P="$(mk org.evoframework.pre 0.1.0-rc1)"
out="$(python3 "$REC" org.evoframework.pre "$P" 2>"$W/err")" && [[ -z "$out" ]] && grep -q 'not recorded' "$W/err" \
    && ok "a version the updater does not compare prints no table and is not an error" \
    || bad "a version the updater does not compare prints no table and is not an error"

if python3 "$REC" org.evoframework.other "$A" >/dev/null 2>&1; then bad "a bundle that names another plugin is refused"; else ok "a bundle that names another plugin is refused"; fi
N="$(mk org.evoframework.nobin 0.1.0 org.evoframework.nobin no-bin)"
if python3 "$REC" org.evoframework.nobin "$N" >/dev/null 2>&1; then bad "a bundle without plugin.bin is refused"; else ok "a bundle without plugin.bin is refused"; fi
if python3 "$REC" org.evoframework.x "$W/absent.tar.gz" >/dev/null 2>&1; then bad "a missing tarball is refused"; else ok "a missing tarball is refused"; fi

# The manifest as the composer writes it: every plugin on the ship list
# named in [plugins], then one table per bundle. It must parse whole, with
# plugin names that begin one another side by side.
# shellcheck source=../../dist/scripts/lib/oop-plugins.sh
source "$REPO/dist/scripts/lib/oop-plugins.sh"
{
    echo 'schema_version = 1'
    echo 'release = "0.1.13.10"'
    echo ''
    echo '[plugins]'
    for entry in "${OOP_PLUGINS[@]}"; do
        IFS=':' read -r p_name _ _ _ <<< "$entry"
        echo "\"$p_name\" = true"
    done
    for entry in "${OOP_PLUGINS[@]}"; do
        IFS=':' read -r p_name _ _ _ <<< "$entry"
        echo ''
        python3 "$REC" "$p_name" "$(mk "$p_name" 0.1.0)"
    done
} > "$W/bundle-manifest.toml"
python3 - "$W/bundle-manifest.toml" "${#OOP_PLUGINS[@]}" <<'PY' && ok "a manifest for the whole ship list parses and names every plugin bundle" || bad "a manifest for the whole ship list parses and names every plugin bundle"
import sys, tomllib
doc = tomllib.load(open(sys.argv[1], "rb"))
n = int(sys.argv[2])
assert doc["release"] == "0.1.13.10"
assert len(doc["plugins"]) == n and all(v is True for v in doc["plugins"].values()), doc["plugins"]
assert sorted(doc["plugin_bundles"]) == sorted(doc["plugins"])
PY
grep -q 'echo "\\"${p_name}\\" = true"' "$HERE/compose-distribution-from-pieces.sh" \
    && grep -q 'plugin-bundle-record.py' "$HERE/compose-distribution-from-pieces.sh" \
    && ok "the composer writes quoted names and one table per plugin bundle" \
    || bad "the composer writes quoted names and one table per plugin bundle"
grep -q 'echo "\\"${p_name}\\" = true"' "$REPO/dist/scripts/build-bundle.sh" \
    && ok "the source-tree bundle builder writes quoted names" || bad "the source-tree bundle builder writes quoted names"

echo ""
echo "plugin-bundle-record: $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
