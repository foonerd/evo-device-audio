#!/usr/bin/env bash
# plugin-defaults-seed-only-if-absent.test.sh — bootstrap writes the
# three distribution plugin files (network, artwork.online, multiroom)
# only when they are absent.
#
# The class this exists for: an upgrade ran bootstrap, bootstrap wrote
# the three files on every run, and a multi-room role set at install, a
# re-enabled artwork provider or any hand edit was replaced by the
# default. The lab boxes ran the defaults, so the loss was invisible
# there.
#
# The shipped text runs: steps 2.6a to 2.6c are cut out of bootstrap.sh
# and evaluated against a scratch plugins.d and the shipped templates,
# with `install` standing in for the privileged one (no -o, no -g).

# The variables set in run_block are read by the bootstrap text eval'd
# there, which shellcheck cannot see.
# shellcheck disable=SC2034
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
BOOTSTRAP="$REPO_ROOT/dist/scripts/bootstrap.sh"
DOC="$REPO_ROOT/INSTALL.md"
DIST="$REPO_ROOT/dist"

PASS=0
FAIL=0
ok()  { echo "PASS  $*"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }

SCRATCH="$(mktemp -d)"
trap 'rm -rf "$SCRATCH"' EXIT

BLOCK="$(awk '/^# 2\.6a — network plugin/{on=1} /^# Step 2\.7: ensure LAN/{exit} on{print}' "$BOOTSTRAP")"
if [[ -z "$BLOCK" ]] || ! grep -q 'MULTIROOM_DEFAULT_PATH' <<<"$BLOCK" || ! grep -q 'MULTIROOM_PATH' <<<"$BLOCK"; then
    echo "FAIL  could not extract steps 2.6a-2.6c from bootstrap.sh" >&2
    exit 1
fi

NET=org.evoframework.network.toml
ART=org.evoframework.artwork.online.toml
MR=org.evoframework.multiroom.evo-native.toml

# Run the block against $1 (a plugins.d). Extra env goes in the caller.
run_block() {
    (
        install() {   # drop -o and -g: the test is not root
            local a=() skip=0 x
            for x in "$@"; do
                if (( skip )); then skip=0; continue; fi
                case "$x" in -o|-g) skip=1 ;; *) a+=("$x") ;; esac
            done
            command install "${a[@]}"
        }
        trap - EXIT
        PLUGINS_D_DIR="$1"
        DIST_DIR="$DIST"
        SERVICE_USER="$(id -un)"
        MULTIROOM_ROLE="${T_ROLE:-}"
        MULTIROOM_GROUP_ID="${T_GROUP:-}"
        MULTIROOM_SOURCE_PCM=""; MULTIROOM_ALSA_PCM=""
        MULTIROOM_GROUP_MEMBERS=""; MULTIROOM_GROUP_MEMBER_ADDRESSES=""
        eval "$BLOCK"
    ) 2>&1
}
sum() { sha256sum "$1" | cut -d' ' -f1; }

# --- every file absent: all three are seeded from the shipped templates -------
D1="$SCRATCH/d1"; mkdir -p "$D1"
out="$(run_block "$D1")" || { bad "the block failed on an empty plugins.d: $out"; }
for f in "$NET" "$ART" "$MR"; do
    if [[ -f "$D1/$f" && "$(sum "$D1/$f")" == "$(sum "$DIST/plugins.d/$f")" ]]; then
        ok "absent: $f is seeded and equals the shipped template"
    else
        bad "absent: $f was not seeded from the template"
    fi
done

# --- present with an operator edit: byte-identical afterwards -----------------
D2="$SCRATCH/d2"; mkdir -p "$D2"
declare -A BEFORE
for f in "$NET" "$ART" "$MR"; do
    { cat "$DIST/plugins.d/$f"; echo "# operator edit for $f"; } > "$D2/$f"
    BEFORE[$f]="$(sum "$D2/$f")"
done
out="$(run_block "$D2")" || bad "the block failed with the files present: $out"
for f in "$NET" "$ART" "$MR"; do
    if [[ "$(sum "$D2/$f")" == "${BEFORE[$f]}" ]] && grep -q "operator edit for $f" "$D2/$f"; then
        ok "present: $f keeps the operator's edit, byte for byte"
    else
        bad "present: $f was overwritten"
    fi
    if grep -q "kept existing .*$f" <<<"$out"; then
        ok "present: the run says it kept $f"
    else
        bad "present: the run does not say it kept $f"
    fi
done

# --- a present file that differs from the default in kind: a multi-room role --
D3="$SCRATCH/d3"; mkdir -p "$D3"
printf 'role = "receiver"\ngroup_id = "11111111-1111-1111-1111-111111111111"\n' > "$D3/$MR"
b="$(sum "$D3/$MR")"
run_block "$D3" >/dev/null || true
if [[ "$(sum "$D3/$MR")" == "$b" ]]; then ok "present: a configured multi-room role survives"; else bad "present: a configured multi-room role was replaced"; fi

# --- an empty file is a present file ------------------------------------------
D4="$SCRATCH/d4"; mkdir -p "$D4"
for f in "$NET" "$ART" "$MR"; do : > "$D4/$f"; done
run_block "$D4" >/dev/null || true
for f in "$NET" "$ART" "$MR"; do
    if [[ -f "$D4/$f" && ! -s "$D4/$f" ]]; then ok "present: an empty $f is kept, not re-seeded"; else bad "present: an empty $f was overwritten"; fi
done

# --- one absent, two present: only the absent one is seeded -------------------
D5="$SCRATCH/d5"; mkdir -p "$D5"
for f in "$NET" "$MR"; do { cat "$DIST/plugins.d/$f"; echo "# mine"; } > "$D5/$f"; done
run_block "$D5" >/dev/null || true
if [[ -f "$D5/$ART" && "$(sum "$D5/$ART")" == "$(sum "$DIST/plugins.d/$ART")" ]] \
   && grep -q '# mine' "$D5/$NET" && grep -q '# mine' "$D5/$MR"; then
    ok "mixed: the absent file is seeded and the two present files are kept"
else
    bad "mixed: wrong result"
fi

# --- an explicit --multiroom-role still writes the multi-room file -------------
D6="$SCRATCH/d6"; mkdir -p "$D6"
{ cat "$DIST/plugins.d/$MR"; echo "# operator edit"; } > "$D6/$MR"
T_ROLE=auto T_GROUP=22222222-2222-2222-2222-222222222222 run_block "$D6" >/dev/null || bad "the explicit role path failed"
if ! grep -q '# operator edit' "$D6/$MR" && grep -q '22222222-2222-2222-2222-222222222222' "$D6/$MR"; then
    ok "explicit --multiroom-role: the multi-room file is written from the flags, over a present file"
else
    bad "explicit --multiroom-role did not write the file"
fi
D7="$SCRATCH/d7"; mkdir -p "$D7"
T_ROLE=auto T_GROUP=33333333-3333-3333-3333-333333333333 run_block "$D7" >/dev/null || bad "the explicit role path failed on an empty dir"
grep -q '33333333-3333-3333-3333-333333333333' "$D7/$MR" && ok "explicit --multiroom-role: writes the file when it is absent" || bad "explicit role with no file wrote nothing"

# --- the toggles still skip a file --------------------------------------------
D8="$SCRATCH/d8"; mkdir -p "$D8"
EVO_INSTALL_NETWORK_PLUGIN_CONFIG=0 EVO_INSTALL_ARTWORK_ONLINE_PLUGIN_CONFIG=0 EVO_INSTALL_MULTIROOM_PLUGIN_CONFIG=0 run_block "$D8" >/dev/null || true
if [[ -z "$(ls -A "$D8")" ]]; then ok "the three EVO_INSTALL_*_PLUGIN_CONFIG=0 toggles still write nothing"; else bad "a toggle did not skip: $(ls "$D8")"; fi

# --- the removed setting does not come back in the installer ------------------
if grep -q 'EVO_PRESERVE_MULTIROOM_TOML' "$REPO_ROOT/dist/scripts/evo-install.sh"; then
    bad "evo-install.sh sets EVO_PRESERVE_MULTIROOM_TOML again"
else
    ok "evo-install.sh does not set EVO_PRESERVE_MULTIROOM_TOML"
fi

# --- the doc says what the code does ------------------------------------------
if grep -q 'a hand edit of one of those files is replaced' "$DOC" "$REPO_ROOT/dist/scripts/evo-install.sh"; then
    bad "a document still says a hand edit of the plugin files is replaced"
else
    ok "no document says a hand edit of the plugin files is replaced"
fi
if grep -q 'default plugin configuration files under `/etc/evo/plugins.d`' "$DOC" && grep -q 'only when' "$DOC"; then
    ok "INSTALL.md says the three files are written only when absent"
else
    bad "INSTALL.md does not say the three files are written only when absent"
fi

# --- the bootstrap comment does not say the file is not written -----------------
# The comment above step 2.6 says the three files are written only when
# absent. A sentence that no multi-room config is written when the role
# flag is unset says the opposite: 2.6b seeds the file when it is absent.
# Joined across the comment wrap, so a re-wrapped sentence is still found.
if sed 's/^# *//' "$BOOTSTRAP" | tr '\n' ' ' | tr -s ' ' | grep -q 'no multi-room config is written'; then
    bad "bootstrap.sh says no multi-room config is written when the role is unset"
else
    ok "bootstrap.sh does not say no multi-room config is written"
fi
if sed 's/^# *//' "$BOOTSTRAP" | tr '\n' ' ' | tr -s ' ' | grep -q 'written only when it is absent'; then
    ok "bootstrap.sh states the file is written only when absent"
else
    bad "bootstrap.sh does not state the files are written only when absent"
fi

# The distribution-tier default is the template. It is not rendered from the
# role flags; only step 2.6c reads them. Joined across the comment wrap.
if sed 's/^# *//' "$BOOTSTRAP" | tr '\n' ' ' | tr -s ' ' | grep -qE "distribution-tier default (\(2\.6b\) )?is rendered from"; then
    bad "bootstrap.sh says the multi-room distribution-tier default is rendered from the role flags"
else
    ok "bootstrap.sh does not say the multi-room default is rendered from the role flags"
fi
if sed 's/^# *//' "$BOOTSTRAP" | tr '\n' ' ' | tr -s ' ' | grep -q 'it does not read the role flags'; then
    ok "bootstrap.sh says the absent-file seed does not read the role flags"
else
    bad "bootstrap.sh does not say the absent-file seed leaves the role flags alone"
fi

# --- no comment calls the multi-room default unconditional --------------------
# The default is written only when the file is absent, and an explicit
# --multiroom-role still writes it (2.6c). Three comments said it was
# installed or shipped unconditionally. Joined across the comment wrap.
MR_TOML="$DIST/plugins.d/org.evoframework.multiroom.evo-native.toml"
joined() { sed 's/^# *//' "$1" | tr '\n' ' ' | tr -s ' '; }
if joined "$BOOTSTRAP" | grep -q 'unconditional default'; then
    bad "bootstrap.sh calls the multi-room default the unconditional default"
else
    ok "bootstrap.sh does not call the multi-room default the unconditional default"
fi
if joined "$BOOTSTRAP" | grep -q 'ships unconditionally'; then
    bad "bootstrap.sh says the multi-room default ships unconditionally"
else
    ok "bootstrap.sh does not say the multi-room default ships unconditionally"
fi
if joined "$MR_TOML" | grep -q 'Shipped unconditionally'; then
    bad "the multi-room default toml says it is shipped unconditionally"
else
    ok "the multi-room default toml does not say it is shipped unconditionally"
fi
if [[ "$(joined "$BOOTSTRAP" | grep -o 'only when the file is absent' | wc -l)" -ge 1 ]] \
    && joined "$BOOTSTRAP" | grep -q 'is written only when the file is absent, and an explicit --multiroom-role still writes the file (2.6c)'; then
    ok "bootstrap.sh states the 2.6b default and the verify comment as written only when absent, with 2.6c still writing"
else
    bad "bootstrap.sh does not say the default is written only when the file is absent and 2.6c still writes"
fi
if joined "$BOOTSTRAP" | grep -q 'only when the file is absent, so every freshly-installed device admits the multiroom plugin' \
    && joined "$BOOTSTRAP" | grep -q '(2.6c) still writes the file when an explicit role is provided'; then
    ok "the 2.6b header says the template is written only when absent and 2.6c still writes"
else
    bad "the 2.6b header does not say the template is written only when absent with 2.6c still writing"
fi
if joined "$MR_TOML" | grep -q 'Written by the installer only when the file is absent' \
    && joined "$MR_TOML" | grep -q 'an explicit `bootstrap.sh --multiroom-role=...` still writes it'; then
    ok "the multi-room default toml says it is written only when absent and an explicit role still writes it"
else
    bad "the multi-room default toml does not say it is written only when absent with an explicit role still writing"
fi

echo ""
echo "plugin-defaults-seed-only-if-absent: ${PASS} passed, ${FAIL} failed"
[[ "$FAIL" -eq 0 ]]
