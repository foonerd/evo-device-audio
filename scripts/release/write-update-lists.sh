#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# write-update-lists.sh — write and sign the documents a device's software
# update reads for one channel, for every triple the plane ships:
#
#   registries/evo-audio-<channel>/<triple>/registry.toml    registry.sig
#   registries/evo-audio-<channel>/<triple>/host-files.toml  host-files.sig
#   host-files/<cut>/<triple>/evo-host-files-<cut>-<triple>.tar.gz
#
# Usage:
#   write-update-lists.sh --artefacts DIR --channel dev|test|prod
#                         --key FILE --source-repo DIR
#                         [--base-url URL] [--valid-days N] [--now RFC3339]
#                         [--only-if-expiring-within DAYS]
#
# --artefacts    a checkout of the artefacts plane whose channel pointer
#                file (channels/<channel>.toml) is the one to publish.
# --key          the Ed25519 private key (PEM) that signs the documents.
# --source-repo  a git checkout of this repository. The cut the pointer
#                file names for evo-device-audio is read from its tag
#                v<cut>; the tag is fetched from the checkout's `origin`
#                when the checkout does not have it.
#
# The registry lists the plugin bundles the pointer file names. The
# host-files document and its carrier are written from the source tree at
# the cut's tag: the wrappers and sudoers files of that cut, its allow
# list and its plugin ship list. A pointer file that names no cut for
# evo-device-audio, or a cut whose tree has no allow list, gets a registry
# and no host-files document.
#
# The documents expire --valid-days after they are written (90 unless
# given). With --only-if-expiring-within DAYS nothing is written while every
# document the channel should have is there and valid for more than DAYS
# more; this is how a scheduled run keeps a channel's lists from expiring
# without rewriting them every time.
#
# Every document is written, signed and verified in a scratch directory
# and copied into --artefacts only when all of them are. A refusal leaves
# --artefacts as it was. Each document pins the key that signed it. Nothing
# is committed or pushed here.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
STEWARD_PIECE="evo-device-audio"
TRIPLES=(aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu armv7-unknown-linux-gnueabihf)

die() { echo "write-update-lists: $*" >&2; exit 1; }

ARTEFACTS="" CHANNEL="" KEY="" SOURCE_REPO="" NOW="" ONLY_IF_WITHIN=""
BASE_URL="https://raw.githubusercontent.com/foonerd/evo-device-audio-artefacts/main"
VALID_DAYS=90
while [ $# -gt 0 ]; do
  case "$1" in
    --artefacts)   ARTEFACTS="${2:?}"; shift 2 ;;
    --channel)     CHANNEL="${2:?}"; shift 2 ;;
    --key)         KEY="${2:?}"; shift 2 ;;
    --source-repo) SOURCE_REPO="${2:?}"; shift 2 ;;
    --base-url)    BASE_URL="${2:?}"; shift 2 ;;
    --valid-days)  VALID_DAYS="${2:?}"; shift 2 ;;
    --now)         NOW="${2:?}"; shift 2 ;;
    --only-if-expiring-within) ONLY_IF_WITHIN="${2:?}"; shift 2 ;;
    *) die "unknown argument $1" ;;
  esac
done
[ -n "$ARTEFACTS" ] && [ -n "$CHANNEL" ] && [ -n "$KEY" ] && [ -n "$SOURCE_REPO" ] \
  || die "--artefacts, --channel, --key and --source-repo are required"
case "$CHANNEL" in dev|test|prod) ;; *) die "channel must be dev, test or prod" ;; esac
[[ "$VALID_DAYS" =~ ^[1-9][0-9]{0,3}$ ]] || die "--valid-days must be a number of days"
[ -z "$ONLY_IF_WITHIN" ] || [[ "$ONLY_IF_WITHIN" =~ ^[1-9][0-9]{0,3}$ ]] \
  || die "--only-if-expiring-within must be a number of days"
[[ "$BASE_URL" == https://* ]] || die "base URL is not HTTPS"
BASE_URL="${BASE_URL%/}"
POINTERS="$ARTEFACTS/channels/$CHANNEL.toml"
[ -f "$POINTERS" ] || die "no pointer file at channels/$CHANNEL.toml"
[ -r "$KEY" ] || die "the signing key is not readable"
git -C "$SOURCE_REPO" rev-parse --git-dir >/dev/null 2>&1 || die "--source-repo is not a git checkout"
if [ -z "$NOW" ]; then NOW="$(date -u +%Y-%m-%dT%H:%M:%SZ)"; fi
[[ "$NOW" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]] || die "--now is not RFC 3339 in UTC"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
STAGE="$WORK/stage" SRC="$WORK/src"
mkdir -p "$STAGE" "$SRC"

# The key that signs is the key the documents pin.
openssl pkey -in "$KEY" -pubout -out "$WORK/pub.pem" 2>/dev/null || die "the signing key cannot be read as a private key"
FINGERPRINT="sha256:$(openssl pkey -pubin -in "$WORK/pub.pem" -outform DER | sha256sum | cut -d' ' -f1)"

# The cut the channel names for the distribution, and its source tree.
CUT="$(python3 - "$POINTERS" "$STEWARD_PIECE" <<'PY'
import sys, tomllib
doc = tomllib.load(open(sys.argv[1], "rb"))
print(next((p.get("version", "") for p in doc.get("pointers", []) if p.get("piece") == sys.argv[2]), ""))
PY
)"
ROOT_ARGS=()
HOST_FILES=0
BUILT_AT=""
if [ -n "$CUT" ]; then
  [[ "$CUT" =~ ^[0-9]+(\.[0-9]+){1,4}$ ]] || die "the cut named for $STEWARD_PIECE is not a dotted version: $CUT"
  TAG="v$CUT"
  if ! git -C "$SOURCE_REPO" rev-parse -q --verify "refs/tags/$TAG^{commit}" >/dev/null; then
    git -C "$SOURCE_REPO" fetch --quiet --depth 1 origin "refs/tags/$TAG:refs/tags/$TAG" \
      || die "tag $TAG is not in --source-repo and could not be fetched from its origin"
  fi
  git -C "$SOURCE_REPO" archive "refs/tags/$TAG" dist | tar -x -C "$SRC" \
    || die "the tree at $TAG could not be read"
  BUILT_AT="$(TZ=UTC git -C "$SOURCE_REPO" log -1 --format=%cd --date=format-local:%Y-%m-%dT%H:%M:%SZ "refs/tags/$TAG^{commit}")"
  [ -f "$SRC/dist/scripts/lib/oop-plugins.sh" ] || die "the tree at $TAG has no plugin ship list"
  ROOT_ARGS=(--root "$SRC")
  if [ -f "$SRC/dist/etc-updater/allow.toml" ]; then
    HOST_FILES=1
  else
    echo "write-update-lists: the tree at $TAG has no allow list; no host-files document is written"
  fi
else
  echo "write-update-lists: channels/$CHANNEL.toml names no cut for $STEWARD_PIECE; no host-files document is written"
fi

# A scheduled run: leave lists that are all there and not close to expiry.
if [ -n "$ONLY_IF_WITHIN" ]; then
  if python3 - "$ARTEFACTS/registries/evo-audio-$CHANNEL" "$NOW" "$ONLY_IF_WITHIN" "$HOST_FILES" "${TRIPLES[@]}" <<'PY'
import datetime as dt, pathlib, sys, tomllib
root, now, days, host_files, *triples = sys.argv[1:]
RFC = "%Y-%m-%dT%H:%M:%SZ"
limit = dt.datetime.strptime(now, RFC) + dt.timedelta(days=int(days))
wanted = [("registry.toml", "registry")] + ([("host-files.toml", "host")] if host_files == "1" else [])
for triple in triples:
    for name, table in wanted:
        path = pathlib.Path(root, triple, name)
        try:
            expires = tomllib.loads(path.read_text())[table]["expires_at"]
            if dt.datetime.strptime(expires, RFC) <= limit:
                sys.exit(1)
        except (OSError, KeyError, ValueError):
            sys.exit(1)
PY
  then
    echo "write-update-lists: channel $CHANNEL: every list is valid for more than $ONLY_IF_WITHIN more days; nothing written"
    exit 0
  fi
fi

# Write everything before the key is used.
DOCS=()
for TRIPLE in "${TRIPLES[@]}"; do
  DIR="registries/evo-audio-$CHANNEL/$TRIPLE"
  python3 "$HERE/generate-registry.py" \
    --artefacts "$ARTEFACTS" --channel "$CHANNEL" --triple "$TRIPLE" \
    --base-url "$BASE_URL" --out "$STAGE/$DIR/registry.toml" \
    --valid-days "$VALID_DAYS" --now "$NOW" --fingerprint "$FINGERPRINT" \
    "${ROOT_ARGS[@]}" >/dev/null
  DOCS+=("$DIR/registry")
  if [ "$HOST_FILES" -eq 1 ]; then
    CARRIER="host-files/$CUT/$TRIPLE/evo-host-files-$CUT-$TRIPLE.tar.gz"
    python3 "$HERE/generate-host-files.py" \
      --release "$CUT" --triple "$TRIPLE" --root "$SRC" \
      --carrier-out "$STAGE/$CARRIER" --carrier-url "$BASE_URL/$CARRIER" \
      --out "$STAGE/$DIR/host-files.toml" \
      --built-at "$BUILT_AT" --valid-days "$VALID_DAYS" --now "$NOW" \
      --fingerprint "$FINGERPRINT" >/dev/null
    DOCS+=("$DIR/host-files")
  fi
done

# Sign, and check each signature the way a device does.
for DOC in "${DOCS[@]}"; do
  openssl pkeyutl -sign -inkey "$KEY" -rawin -in "$STAGE/$DOC.toml" -out "$STAGE/$DOC.sig"
  [ "$(stat -c %s "$STAGE/$DOC.sig")" -eq 64 ] || die "$DOC.sig is not a 64-byte Ed25519 signature"
  openssl pkeyutl -verify -pubin -inkey "$WORK/pub.pem" -rawin \
    -in "$STAGE/$DOC.toml" -sigfile "$STAGE/$DOC.sig" >/dev/null \
    || die "$DOC.sig does not verify"
done

# A channel that has no host-files document must not keep an older one.
if [ "$HOST_FILES" -eq 0 ]; then
  for TRIPLE in "${TRIPLES[@]}"; do
    rm -f "$ARTEFACTS/registries/evo-audio-$CHANNEL/$TRIPLE/host-files.toml" \
          "$ARTEFACTS/registries/evo-audio-$CHANNEL/$TRIPLE/host-files.sig"
  done
fi
cp -a "$STAGE/." "$ARTEFACTS/"

echo "write-update-lists: channel $CHANNEL, cut ${CUT:-none}, key $FINGERPRINT"
for DOC in "${DOCS[@]}"; do
  echo "  $DOC.toml $(sha256sum "$ARTEFACTS/$DOC.toml" | cut -c1-12) expires $(grep -m1 '^expires_at' "$ARTEFACTS/$DOC.toml" | cut -d'"' -f2)"
done
