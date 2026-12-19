#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# test-write-update-lists.sh — the update lists written for a channel.
#
# Builds a source checkout with one tagged cut, an artefacts plane with a
# pointer file and plugin bundles for that cut, and a throwaway signing key,
# then checks what write-update-lists.sh writes and what it refuses.
#
# Usage: test-write-update-lists.sh [--keep DIR]
#
# With --keep, a run that passed leaves the written plane in DIR/plane and
# the signing key's public half, as a device's trust directory holds it, in
# DIR/trust.d. The documents were written at 2026-12-01T10:00:00Z.
set -euo pipefail
KEEP=""
if [ "${1:-}" = "--keep" ]; then KEEP="${2:?--keep needs a directory}"; fi
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
RUN="$HERE/write-update-lists.sh"
W="$(mktemp -d)"; trap 'rm -rf "$W"' EXIT
PASS=0; FAIL=0
ok() { PASS=$((PASS+1)); echo "PASS  $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL  $1"; }
check() { if "${@:2}"; then ok "$1"; else bad "$1"; fi; }

CUT=9.9.9.1
TRIPLES="aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu armv7-unknown-linux-gnueabihf"
PLUGINS="org.evoframework.artwork.local org.evoframework.network"
NOW=2026-12-01T10:00:00Z
BASE=https://plane.example/main

# A source checkout: this tree's dist/, committed and tagged as the cut.
SRCREPO="$W/source"
mkdir -p "$SRCREPO/dist/scripts/lib"
cp -r "$REPO/dist/bin" "$REPO/dist/sudoers.d" "$REPO/dist/etc-updater" "$SRCREPO/dist/"
cp "$REPO/dist/scripts/lib/oop-plugins.sh" "$SRCREPO/dist/scripts/lib/"
git -C "$SRCREPO" init -q
git -C "$SRCREPO" add -A
GIT_AUTHOR_DATE=2026-11-30T08:00:00Z GIT_COMMITTER_DATE=2026-11-30T08:00:00Z \
  git -C "$SRCREPO" -c user.name=test -c user.email=test@example.invalid commit -q -m cut
git -C "$SRCREPO" tag "v$CUT"

# A plane: the pointer file and one bundle per plugin and triple.
plane() {
  local dir="$1"; shift
  mkdir -p "$dir/channels"
  {
    echo 'schema_version = 0'; echo 'publisher = "org.evoframework"'
    echo 'channel = "test"'; echo 'updated_at = "2026-12-01T09:00:00Z"'; echo
    for piece in "$@"; do
      echo '[[pointers]]'; echo "piece = \"$piece\""; echo "version = \"$CUT\""; echo
    done
  } > "$dir/channels/test.toml"
  for p in $PLUGINS; do
    for t in $TRIPLES; do
      mkdir -p "$W/b/$p" "$dir/bundles/$p/$t"
      printf '[plugin]\nname = "%s"\nversion = "0.1.0"\n' "$p" > "$W/b/$p/manifest.toml"
      printf '%s %s\n' "$p" "$t" > "$W/b/$p/plugin.bin"
      tar -C "$W/b" -czf "$dir/bundles/$p/$t/$p-$CUT-$t.tar.gz" "$p"
    done
  done
}
PLANE="$W/plane"
# shellcheck disable=SC2086
plane "$PLANE" evo-device-audio $PLUGINS

openssl genpkey -algorithm ed25519 -out "$W/key.pem" 2>/dev/null
openssl pkey -in "$W/key.pem" -pubout -out "$W/pub.pem"
FP="sha256:$(openssl pkey -pubin -in "$W/pub.pem" -outform DER | sha256sum | cut -d' ' -f1)"

run() { bash "$RUN" --artefacts "$1" --channel test --key "$W/key.pem" \
  --source-repo "$SRCREPO" --base-url "$BASE" --now "$NOW" "${@:2}"; }

run "$PLANE" > "$W/out.txt"

all_written() {
  local t
  for t in $TRIPLES; do
    for f in registry.toml registry.sig host-files.toml host-files.sig; do
      [ -s "$PLANE/registries/evo-audio-test/$t/$f" ] || return 1
    done
    [ -s "$PLANE/host-files/$CUT/$t/evo-host-files-$CUT-$t.tar.gz" ] || return 1
  done
}
check "a registry, a host-files document and a carrier are written for every triple" all_written

all_verify() {
  local t d
  for t in $TRIPLES; do
    for d in registry host-files; do
      openssl pkeyutl -verify -pubin -inkey "$W/pub.pem" -rawin \
        -in "$PLANE/registries/evo-audio-test/$t/$d.toml" \
        -sigfile "$PLANE/registries/evo-audio-test/$t/$d.sig" >/dev/null 2>&1 || return 1
    done
  done
}
check "every signature verifies under the signing key" all_verify

documents_agree() { python3 - "$PLANE" "$CUT" "$FP" "$BASE" "$REPO" <<'PY'
import hashlib, sys, tomllib
plane, cut, fp, base, repo = sys.argv[1:6]
allow = tomllib.load(open(f"{repo}/dist/etc-updater/allow.toml", "rb"))["file"]
arch = {"aarch64-unknown-linux-gnu": "aarch64", "x86_64-unknown-linux-gnu": "x86_64",
        "armv7-unknown-linux-gnueabihf": "armv7"}
for triple, a in arch.items():
    d = f"{plane}/registries/evo-audio-test/{triple}"
    reg = tomllib.load(open(f"{d}/registry.toml", "rb"))
    assert reg["registry"]["name"] == "evo-audio-test"
    assert reg["registry"]["public_key_fingerprint"] == fp
    assert reg["registry"]["expires_at"] == "2027-03-01T10:00:00Z", reg["registry"]["expires_at"]
    names = [p["name"] for p in reg["plugins"]]
    assert names == ["org.evoframework.artwork.local", "org.evoframework.network"], names
    for p in reg["plugins"]:
        v = p["versions"][0]
        rel = f"bundles/{p['name']}/{triple}/{p['name']}-{cut}-{triple}.tar.gz"
        assert v["url"] == f"{base}/{rel}" and v["version"] == "0.1.0"
        assert v["sha256"] == hashlib.sha256(open(f"{plane}/{rel}", "rb").read()).hexdigest()
    host = tomllib.load(open(f"{d}/host-files.toml", "rb"))
    h = host["host"]
    assert h["release"] == cut and h["architecture"] == a
    assert h["built_at_utc"] == "2026-11-30T08:00:00Z", h["built_at_utc"]
    assert h["public_key_fingerprint"] == fp
    carrier = f"host-files/{cut}/{triple}/evo-host-files-{cut}-{triple}.tar.gz"
    assert h["url"] == f"{base}/{carrier}"
    assert h["sha256"] == hashlib.sha256(open(f"{plane}/{carrier}", "rb").read()).hexdigest()
    assert sorted((f["kind"], f["name"]) for f in host["files"]) == sorted((f["kind"], f["name"]) for f in allow)
PY
}
check "the documents name the cut, the bundles, the carrier and the signing key" documents_agree

# The same inputs at the same moment write the same bytes.
cp -a "$PLANE" "$W/plane-first"
run "$PLANE" >/dev/null
check "a second run with the same inputs changes nothing" diff -r -q "$PLANE" "$W/plane-first"

# The host files come from the cut's tag, not from the checkout's later state.
echo '# later change' >> "$SRCREPO/dist/bin/evo-rtc-wake"
git -C "$SRCREPO" -c user.name=test -c user.email=test@example.invalid commit -q -a -m later
run "$PLANE" >/dev/null
check "the host files are read from the cut's tag, not from a later commit" diff -r -q "$PLANE" "$W/plane-first"

# A scheduled run writes only when a list is missing or close to expiry.
# The lists above were written at $NOW and are valid for 90 days.
run "$PLANE" --now 2026-12-20T10:00:00Z --only-if-expiring-within 60 >/dev/null
check "a scheduled run leaves lists that have more than the margin left" diff -r -q "$PLANE" "$W/plane-first"
cp -a "$PLANE" "$W/plane5"
run "$W/plane5" --now 2027-01-05T10:00:00Z --only-if-expiring-within 60 >/dev/null
rewritten() { grep -q 'expires_at = "2027-04-05T10:00:00Z"' "$W/plane5/registries/evo-audio-test/x86_64-unknown-linux-gnu/registry.toml" \
  && grep -q 'expires_at = "2027-04-05T10:00:00Z"' "$W/plane5/registries/evo-audio-test/armv7-unknown-linux-gnueabihf/host-files.toml"; }
check "a scheduled run rewrites lists that are inside the margin" rewritten
cp -a "$PLANE" "$W/plane6"
rm "$W/plane6/registries/evo-audio-test/aarch64-unknown-linux-gnu/host-files.toml"
run "$W/plane6" --now 2026-12-20T10:00:00Z --only-if-expiring-within 60 >/dev/null
check "a scheduled run writes a list that is missing" test -s "$W/plane6/registries/evo-audio-test/aarch64-unknown-linux-gnu/host-files.toml"

# A refusal leaves the plane as it was.
PLANE2="$W/plane2"
# shellcheck disable=SC2086
plane "$PLANE2" evo-device-audio $PLUGINS
rm "$PLANE2/bundles/org.evoframework.network/armv7-unknown-linux-gnueabihf/org.evoframework.network-$CUT-armv7-unknown-linux-gnueabihf.tar.gz"
cp -a "$PLANE2" "$W/plane2-before"
if run "$PLANE2" >/dev/null 2>&1; then bad "a bundle missing from the plane is refused"; else ok "a bundle missing from the plane is refused"; fi
check "a refusal leaves the plane as it was" diff -r -q "$PLANE2" "$W/plane2-before"

# A channel that names no cut for the distribution gets a registry only,
# and loses a host-files document left from before.
PLANE3="$W/plane3"
# shellcheck disable=SC2086
plane "$PLANE3" $PLUGINS
mkdir -p "$PLANE3/registries/evo-audio-test/x86_64-unknown-linux-gnu"
echo stale > "$PLANE3/registries/evo-audio-test/x86_64-unknown-linux-gnu/host-files.toml"
echo stale > "$PLANE3/registries/evo-audio-test/x86_64-unknown-linux-gnu/host-files.sig"
run "$PLANE3" > "$W/out3.txt"
registry_only() {
  local t
  for t in $TRIPLES; do
    [ -s "$PLANE3/registries/evo-audio-test/$t/registry.toml" ] || return 1
    [ ! -e "$PLANE3/registries/evo-audio-test/$t/host-files.toml" ] || return 1
    [ ! -e "$PLANE3/registries/evo-audio-test/$t/host-files.sig" ] || return 1
  done
  [ ! -e "$PLANE3/host-files" ]
}
check "a channel with no cut for the distribution gets a registry and no host-files document" registry_only

# A cut whose tag cannot be found is refused.
PLANE4="$W/plane4"
# shellcheck disable=SC2086
plane "$PLANE4" evo-device-audio $PLUGINS
sed -i '0,/version = "'"$CUT"'"/s//version = "8.8.8.8"/' "$PLANE4/channels/test.toml"
if run "$PLANE4" >/dev/null 2>&1; then bad "a cut with no tag is refused"; else ok "a cut with no tag is refused"; fi

# Arguments.
if bash "$RUN" --artefacts "$PLANE" --channel test --key "$W/key.pem" --source-repo "$SRCREPO" --base-url http://plane.example >/dev/null 2>&1; then bad "a base URL that is not HTTPS is refused"; else ok "a base URL that is not HTTPS is refused"; fi
if bash "$RUN" --artefacts "$PLANE" --channel beta --key "$W/key.pem" --source-repo "$SRCREPO" >/dev/null 2>&1; then bad "an unknown channel is refused"; else ok "an unknown channel is refused"; fi
if bash "$RUN" --artefacts "$PLANE" --channel test --key "$W/pub.pem" --source-repo "$SRCREPO" >/dev/null 2>&1; then bad "a key that is not a private key is refused"; else ok "a key that is not a private key is refused"; fi

echo "write-update-lists: $PASS passed, $FAIL failed"; [[ $FAIL -eq 0 ]]
if [ -n "$KEEP" ]; then
  mkdir -p "$KEEP/trust.d"
  cp -a "$W/plane-first" "$KEEP/plane"
  cp "$W/pub.pem" "$KEEP/trust.d/publisher.pem"
  printf '[authorisation]\nname_prefixes = ["org.evoframework.*"]\n' > "$KEEP/trust.d/publisher.meta.toml"
fi
