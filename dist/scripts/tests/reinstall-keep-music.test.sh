#!/usr/bin/env bash
# reinstall-keep-music.test.sh — `--mode=reinstall --keep-music`
# returns the host to vanilla, installs, and puts the music library
# back byte-for-byte; a run that cannot prove the library is back
# fails.
#
# The functions under test are extracted from evo-install.sh, so the
# test cannot drift from the shipped code. The order of the steps in
# the dispatch is read from the shipped file.

# The KEEP_MUSIC_* and MUSIC_HASH_* variables are read by the functions
# eval'd out of the installer, which shellcheck cannot see.
# shellcheck disable=SC2034
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALLER="$(cd "$SCRIPT_DIR/.." && pwd)/evo-install.sh"
DOC="$(cd "$SCRIPT_DIR/../../.." && pwd)/INSTALL.md"

PASS=0
FAIL=0
ok()  { echo "PASS  $*"; PASS=$((PASS + 1)); }
bad() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }

SCRATCH="$(mktemp -d)"
trap 'rm -rf "$SCRATCH"' EXIT

# --- the flag belongs to the reinstall alone ---------------------
# The refusal precedes every check of the host, so it can be read
# from an unprivileged run.
for args in "--keep-music" "--mode=install --keep-music" "--mode=wipe-config --keep-music" "--mode=wipe-user-data --keep-music"; do
    # shellcheck disable=SC2086
    out="$(bash "$INSTALLER" $args 2>&1)" && rc=0 || rc=$?
    if [[ "$rc" -eq 1 ]] && grep -q -- '--keep-music is valid only with --mode=reinstall' <<<"$out"; then
        ok "refused with exit 1: $args"
    else
        bad "not refused (rc=$rc): $args"
    fi
done

if grep -q 'PRIMITIVE_ID="p2k_full_reinstall_keeping_music"' "$INSTALLER" \
    && grep -q 'PRIMITIVE_ID="p2_full_wipe_and_reinstall"' "$INSTALLER"; then
    ok "the keep run has its own primitive id; the p2 id is unchanged"
else
    bad "primitive ids: p2k missing or p2 changed"
fi

# --- extract the shipped functions --------------------------------
for fn in snapshot_music_hashes keep_music_hash_usable keep_music_hash_ok \
          keep_music_aside_state keep_music_preflight_fresh keep_music_no_mounts_under \
          keep_music_set_aside keep_music_merge keep_music_restore keep_music_clear_aside \
          keep_music_take_aside keep_music_finish modified_conffiles apply_packaged_conffiles \
          keep_conf_path_skipped installer_managed_packages stage_packaged_conffiles installer_exit; do
    body="$(awk -v n="$fn" '$0 ~ "^"n"\\(\\) \\{" {on=1} on{print} on&&/^\}$/{exit}' "$INSTALLER")"
    if [[ -z "$body" ]]; then
        echo "FAIL  could not extract $fn" >&2
        exit 1
    fi
    eval "$body"
done

# The skip lists, read from the shipped file.
eval "$(grep -m1 '^KEEP_CONF_SKIP_PACKAGES=' "$INSTALLER")"
eval "$(grep -m1 '^KEEP_CONF_SKIP_PATHS=' "$INSTALLER")"

# --- the hash gate ------------------------------------------------
H="1111111111111111111111111111111111111111111111111111111111111111"
keep_music_hash_ok "$H" "$H"                     && ok "equal hashes pass" || bad "equal hashes did not pass"
keep_music_hash_ok "" "$H"                       && bad "a missing PRE hash passed" || ok "a missing PRE hash fails"
keep_music_hash_ok "$H" ""                       && bad "a missing POST hash passed" || ok "a missing POST hash fails"
keep_music_hash_ok "" ""                         && bad "two empty hashes passed" || ok "two empty hashes fail (empty is not equal)"
keep_music_hash_ok "no_music_library" "no_music_library" \
                                                 && bad "no_music_library == no_music_library passed" || ok "the no-library marker is not a hash"
keep_music_hash_ok "$H" "2222222222222222222222222222222222222222222222222222222222222222" \
                                                 && bad "a differing hash passed" || ok "a differing hash fails"

# --- set aside and put back: a real rename on a real tree ----------
mk_library() {  # $1 = state dir
    mkdir -p "$1/music/INTERNAL/Album One" "$1/music/USB" "$1/music/NAS" "$1/music/.hidden"
    printf 'track-a\n' > "$1/music/INTERNAL/Album One/01.flac"
    printf 'track-b\n' > "$1/music/INTERNAL/Album One/02 spaced name.flac"
    printf 'dot\n'     > "$1/music/.hidden/.keep"
    printf 'top\n'     > "$1/music/loose.mp3"
}
skeleton() {  # what the install recreates: empty INTERNAL/USB/NAS
    mkdir -p "$1/music/INTERNAL" "$1/music/USB" "$1/music/NAS"
}

S1="$SCRATCH/s1"; A1="$SCRATCH/aside1"
mkdir -p "$S1"; mk_library "$S1"
MUSIC_HASH_PRE=""; MUSIC_HASH_POST=""; MUSIC_HASH_PRESERVED="true"; KEEP_MUSIC_IS_ASIDE=0
rc=0; keep_music_take_aside "$S1/music" "$A1" >/dev/null 2>&1 || rc=$?
if [[ "$rc" -eq 0 && ! -e "$S1/music" && -d "$A1/tree/INTERNAL/Album One" && -s "$A1/pre-hash" && "$KEEP_MUSIC_IS_ASIDE" == "1" ]]; then
    ok "take_aside: tree renamed aside, hash recorded, flag set"
else
    bad "take_aside: rc=$rc aside-state wrong"
fi
if [[ "$(<"$A1/pre-hash")" == "$MUSIC_HASH_PRE" ]] && keep_music_hash_usable "$MUSIC_HASH_PRE"; then
    ok "take_aside: the recorded hash is the one held in MUSIC_HASH_PRE"
else
    bad "take_aside: recorded hash differs from MUSIC_HASH_PRE"
fi

ino_before="$(stat -c %i "$A1/tree/loose.mp3")"
rm -rf "$S1"            # the wipe
mkdir -p "$S1"; skeleton "$S1"   # the install
rc=0; keep_music_finish "$S1/music" "$A1" >/dev/null 2>&1 || rc=$?
if [[ "$rc" -eq 0 && "$MUSIC_HASH_PRESERVED" == "true" && "$MUSIC_HASH_POST" == "$MUSIC_HASH_PRE" ]]; then
    ok "finish: library back, post hash == pre hash"
else
    bad "finish: rc=$rc preserved=$MUSIC_HASH_PRESERVED pre=$MUSIC_HASH_PRE post=$MUSIC_HASH_POST"
fi
if [[ "$(stat -c %i "$S1/music/loose.mp3")" == "$ino_before" ]]; then
    ok "finish: files were renamed, not copied (same inode)"
else
    bad "finish: a file changed inode — it was copied"
fi
if [[ ! -e "$A1" && "$KEEP_MUSIC_IS_ASIDE" == "0" ]]; then
    ok "finish: aside record removed after the hash matched"
else
    bad "finish: aside record left behind after a matching hash"
fi

# --- a missing hash fails the run ----------------------------------
# (a) no usable hash before the move: nothing is moved.
S2="$SCRATCH/s2"; A2="$SCRATCH/aside2"; mkdir -p "$S2"
MUSIC_HASH_PRE=""; KEEP_MUSIC_IS_ASIDE=0
rc=0; keep_music_take_aside "$S2/music" "$A2" >/dev/null 2>&1 || rc=$?
if [[ "$rc" -eq 1 && ! -e "$A2" && "$KEEP_MUSIC_IS_ASIDE" == "0" ]]; then
    ok "no library to hash: take_aside returns 1 and moves nothing"
else
    bad "no library to hash: rc=$rc aside=$([[ -e "$A2" ]] && echo present || echo absent)"
fi

# (b) the pre hash is lost: the run fails and the saved files stay.
S3="$SCRATCH/s3"; A3="$SCRATCH/aside3"; mkdir -p "$S3"; mk_library "$S3"
MUSIC_HASH_PRE=""; KEEP_MUSIC_IS_ASIDE=0
keep_music_take_aside "$S3/music" "$A3" >/dev/null 2>&1
rm -rf "$S3"; mkdir -p "$S3"; skeleton "$S3"
MUSIC_HASH_PRE=""        # the hash is missing at the check
rc=0; keep_music_finish "$S3/music" "$A3" >/dev/null 2>&1 || rc=$?
if [[ "$rc" -ne 0 && "$MUSIC_HASH_PRESERVED" == "false" && -s "$S3/music/loose.mp3" && -e "$A3/pre-hash" ]]; then
    ok "missing pre hash: finish fails, MUSIC_HASH_PRESERVED=false, aside record kept"
else
    bad "missing pre hash: rc=$rc preserved=$MUSIC_HASH_PRESERVED"
fi

# (c) a file missing after the move back: the run fails.
S4="$SCRATCH/s4"; A4="$SCRATCH/aside4"; mkdir -p "$S4"; mk_library "$S4"
keep_music_take_aside "$S4/music" "$A4" >/dev/null 2>&1
rm -rf "$S4"; mkdir -p "$S4"; skeleton "$S4"
rm -f "$A4/tree/loose.mp3"
rc=0; keep_music_finish "$S4/music" "$A4" >/dev/null 2>&1 || rc=$?
if [[ "$rc" -ne 0 && "$MUSIC_HASH_PRESERVED" == "false" && -e "$A4/pre-hash" ]]; then
    ok "a missing track: finish fails, hash mismatch kept visible"
else
    bad "a missing track: rc=$rc preserved=$MUSIC_HASH_PRESERVED"
fi

# (d) a changed byte after the move back: the run fails.
S5="$SCRATCH/s5"; A5="$SCRATCH/aside5"; mkdir -p "$S5"; mk_library "$S5"
keep_music_take_aside "$S5/music" "$A5" >/dev/null 2>&1
rm -rf "$S5"; mkdir -p "$S5"; skeleton "$S5"
printf 'tampered\n' > "$A5/tree/loose.mp3"
rc=0; keep_music_finish "$S5/music" "$A5" >/dev/null 2>&1 || rc=$?
[[ "$rc" -ne 0 && "$MUSIC_HASH_PRESERVED" == "false" ]] && ok "a changed byte: finish fails" || bad "a changed byte: rc=$rc preserved=$MUSIC_HASH_PRESERVED"

# --- merge never overwrites -----------------------------------------
S6="$SCRATCH/s6"; A6="$SCRATCH/aside6"; mkdir -p "$S6"; mk_library "$S6"
keep_music_take_aside "$S6/music" "$A6" >/dev/null 2>&1
rm -rf "$S6"; mkdir -p "$S6"; skeleton "$S6"
printf 'NEW\n' > "$S6/music/loose.mp3"      # same name, written since
rc=0; keep_music_restore "$S6/music" "$A6" >/dev/null 2>&1 || rc=$?
if [[ "$rc" -ne 0 && "$(<"$S6/music/loose.mp3")" == "NEW" && "$(<"$A6/tree/loose.mp3")" == "top" ]]; then
    ok "merge refuses to overwrite: both copies intact, restore returns non-zero"
else
    bad "merge overwrote or lost a file (rc=$rc)"
fi

# --- aside state: fresh, resume, conflict -----------------------------
S7="$SCRATCH/s7"; A7="$SCRATCH/aside7"; mkdir -p "$S7"; mk_library "$S7"
[[ "$(keep_music_aside_state "$S7/music" "$A7")" == "fresh" ]] && ok "state: nothing aside is fresh" || bad "state: nothing aside was not fresh"
keep_music_take_aside "$S7/music" "$A7" >/dev/null 2>&1
mkdir -p "$S7"; skeleton "$S7"
[[ "$(keep_music_aside_state "$S7/music" "$A7")" == "resume" ]] && ok "state: library aside, live dir empty is resume" || bad "state: expected resume"
printf 'x\n' > "$S7/music/INTERNAL/new.flac"
[[ "$(keep_music_aside_state "$S7/music" "$A7")" == "conflict" ]] && ok "state: library aside and files live is conflict" || bad "state: expected conflict"
rm -f "$S7/music/INTERNAL/new.flac"
rm -f "$A7/pre-hash"
[[ "$(keep_music_aside_state "$S7/music" "$A7")" == "conflict" ]] && ok "state: saved tree with no hash record is conflict" || bad "state: tree without record was not a conflict"
# a hash record with no tree: fresh while the live library still matches it
S8="$SCRATCH/s8"; A8="$SCRATCH/aside8"; mkdir -p "$S8" "$A8"; mk_library "$S8"
snapshot_music_hashes "$S8/music" 2>/dev/null > "$A8/pre-hash"
[[ "$(keep_music_aside_state "$S8/music" "$A8")" == "fresh" ]] && ok "state: stale record that matches the live library is fresh" || bad "state: matching stale record not fresh"
printf 'more\n' > "$S8/music/added.mp3"
[[ "$(keep_music_aside_state "$S8/music" "$A8")" == "conflict" ]] && ok "state: stale record that no longer matches is conflict" || bad "state: differing stale record not a conflict"

# --- the preflight refusals -------------------------------------------
S9="$SCRATCH/s9"; mkdir -p "$S9"; mk_library "$S9"
keep_music_preflight_fresh "$S9/music" "$SCRATCH/aside9" >/dev/null 2>&1 && ok "preflight: a plain library on the aside filesystem passes" || bad "preflight: refused a good library"
ln -s "$S9/music" "$S9/music-link"
keep_music_preflight_fresh "$S9/music-link" "$SCRATCH/aside9" >/dev/null 2>&1 && bad "preflight: passed a symlink" || ok "preflight: a symlinked library is refused"
keep_music_preflight_fresh "$S9/absent" "$SCRATCH/aside9" >/dev/null 2>&1 && bad "preflight: passed a missing library" || ok "preflight: a missing library is refused"
if [[ -d /dev/shm && "$(stat -c %d /dev/shm)" != "$(stat -c %d "$SCRATCH")" ]]; then
    keep_music_preflight_fresh "$S9/music" "/dev/shm/evo-keep-music-aside-probe" >/dev/null 2>&1 \
        && bad "preflight: passed a different filesystem" || ok "preflight: an aside on another filesystem is refused"
else
    echo "SKIP  preflight cross-filesystem (no second filesystem at hand)"
fi
mountpoint() { [[ "${*: -1}" == "$S9/music" ]]; }    # a stand-in mount, by path (the last argument)
keep_music_preflight_fresh "$S9/music" "$SCRATCH/aside9" >/dev/null 2>&1 && bad "preflight: passed a mountpoint" || ok "preflight: a mountpoint library is refused"
unset -f mountpoint

# --- the move back never writes into a mount ----------------------------
S10="$SCRATCH/s10"; A10="$SCRATCH/aside10"; mkdir -p "$S10"; mk_library "$S10"
keep_music_take_aside "$S10/music" "$A10" >/dev/null 2>&1
rm -rf "$S10"; mkdir -p "$S10"; skeleton "$S10"
mountpoint() { [[ "${*: -1}" == "$S10/music/USB" ]]; }
mkdir -p "$A10/tree/USB/stick"; printf 'on-usb\n' > "$A10/tree/USB/stick/x.mp3"
rc=0; keep_music_merge "$A10/tree" "$S10/music" >/dev/null 2>&1 || rc=$?
if [[ "$rc" -ne 0 && ! -e "$S10/music/USB/stick" && -s "$A10/tree/USB/stick/x.mp3" ]]; then
    ok "merge: files saved under a directory that is now a mount stay put and fail the run"
else
    bad "merge wrote into, or lost files for, a mount (rc=$rc)"
fi
unset -f mountpoint

# --- an empty saved mountpoint under a mount is dropped, the aside clears ----
# The field case: the drive is unmounted for the set-aside, so the saved
# tree holds the empty mountpoint USB/Audio; the plugin remounts the
# drive at music/USB/Audio before the move back.
mk_mp_library() {  # $1 = state dir
    mk_library "$1"; mkdir -p "$1/music/USB/Audio"
}
S11="$SCRATCH/s11"; A11="$SCRATCH/aside11"; mkdir -p "$S11"; mk_mp_library "$S11"
MUSIC_HASH_PRE=""; MUSIC_HASH_POST=""; MUSIC_HASH_PRESERVED="true"; KEEP_MUSIC_IS_ASIDE=0; KEEP_MUSIC_RECORD_LEFT=0
keep_music_take_aside "$S11/music" "$A11" >/dev/null 2>&1
rm -rf "$S11"; mkdir -p "$S11"; skeleton "$S11"; mkdir -p "$S11/music/USB/Audio"
mountpoint() { [[ "${*: -1}" == "$S11/music/USB/Audio" ]]; }
rc=0; keep_music_finish "$S11/music" "$A11" >/dev/null 2>&1 || rc=$?
unset -f mountpoint
if [[ "$rc" -eq 0 && "$MUSIC_HASH_PRESERVED" == "true" && ! -e "$A11" && "$KEEP_MUSIC_IS_ASIDE" == "0" && "$KEEP_MUSIC_RECORD_LEFT" == "0" && -f "$S11/music/loose.mp3" ]]; then
    ok "merge: an empty saved mountpoint under a now-mounted destination is dropped; the aside is gone"
else
    bad "empty saved mountpoint under a mount left the aside (rc=$rc preserved=$MUSIC_HASH_PRESERVED aside=$([[ -e $A11 ]] && echo present || echo gone) flag=$KEEP_MUSIC_IS_ASIDE)"
fi

# A chain of empty directories under the mount goes too.
S12="$SCRATCH/s12"; A12="$SCRATCH/aside12"; mkdir -p "$S12"; mk_library "$S12"; mkdir -p "$S12/music/USB/Audio/a/b"
keep_music_take_aside "$S12/music" "$A12" >/dev/null 2>&1
rm -rf "$S12"; mkdir -p "$S12"; skeleton "$S12"; mkdir -p "$S12/music/USB/Audio"
mountpoint() { [[ "${*: -1}" == "$S12/music/USB/Audio" ]]; }
rc=0; keep_music_merge "$A12/tree" "$S12/music" >/dev/null 2>&1 || rc=$?
unset -f mountpoint
if [[ "$rc" -eq 0 && ! -e "$A12/tree/USB" && ! -e "$S12/music/USB/Audio/a" ]]; then
    ok "merge: a chain of empty saved directories under a mount is removed; nothing written into the mount"
else
    bad "merge: empty chain under a mount (rc=$rc)"
fi

# A saved file under that mount still fails and stays; so does a symlink.
for kind in file link; do
    S13="$SCRATCH/s13$kind"; A13="$SCRATCH/aside13$kind"; mkdir -p "$S13"; mk_library "$S13"; mkdir -p "$S13/music/USB/Audio/sub"
    if [[ "$kind" == "file" ]]; then printf 'x\n' > "$S13/music/USB/Audio/sub/t.mp3"; else ln -s /nonexistent "$S13/music/USB/Audio/sub/l"; fi
    keep_music_take_aside "$S13/music" "$A13" >/dev/null 2>&1
    rm -rf "$S13"; mkdir -p "$S13"; skeleton "$S13"; mkdir -p "$S13/music/USB/Audio"
    mountpoint() { [[ "${*: -1}" == "$S13/music/USB/Audio" ]]; }
    KEEP_MUSIC_IS_ASIDE=1; KEEP_MUSIC_RECORD_LEFT=0
    rc=0; keep_music_finish "$S13/music" "$A13" >/dev/null 2>&1 || rc=$?
    unset -f mountpoint
    # A file moves the hash, so the run fails. A symlink is not hashed:
    # the run passes, the link stays in the aside, and the record is
    # reported as left (never deleted).
    if [[ "$kind" == "file" ]]; then
        if [[ "$rc" -ne 0 && "$MUSIC_HASH_PRESERVED" == "false" && -e "$A13/tree/USB/Audio/sub/t.mp3" && "$KEEP_MUSIC_IS_ASIDE" == "1" ]]; then
            ok "finish: a saved file under a mount fails the run and stays in the aside"
        else
            bad "finish: a saved file under a mount (rc=$rc)"
        fi
    elif [[ -L "$A13/tree/USB/Audio/sub/l" && "$KEEP_MUSIC_RECORD_LEFT" == "1" ]]; then
        ok "finish: a saved symlink under a mount is never deleted; the record is reported as left"
    else
        bad "finish: a saved symlink under a mount (rc=$rc left=$KEEP_MUSIC_RECORD_LEFT)"
    fi
done

# --- the exit note is true ----------------------------------------------------
S14="$SCRATCH/s14"; A14="$SCRATCH/aside14"; mkdir -p "$S14"; mk_library "$S14"
keep_music_take_aside "$S14/music" "$A14" >/dev/null 2>&1
rm -rf "$S14"; mkdir -p "$S14"; skeleton "$S14"
KEEP_MUSIC_RECORD_LEFT=0; WORK_DIR=""; KEEP_MUSIC_ASIDE="$A14"
real_clear="$(declare -f keep_music_clear_aside)"
keep_music_clear_aside() { return 1; }
rc=0; keep_music_finish "$S14/music" "$A14" >/dev/null 2>&1 || rc=$?
eval "$real_clear"
note="$(installer_exit 2>&1 >/dev/null || true)"
if [[ "$rc" -eq 0 && "$KEEP_MUSIC_IS_ASIDE" == "0" && "$KEEP_MUSIC_RECORD_LEFT" == "1" \
      && "$note" == *"library is back and its hash matches"* && "$note" != *"is set aside at"* ]]; then
    ok "exit note: hash matched, record left -> says the library is back and the record could not be removed"
else
    bad "exit note after a matched hash with a record left: $note"
fi
KEEP_MUSIC_IS_ASIDE=1; KEEP_MUSIC_RECORD_LEFT=0
note="$(installer_exit 2>&1 >/dev/null || true)"
[[ "$note" == *"is set aside at"* ]] && ok "exit note: a library really aside is still named" || bad "exit note lost the set-aside notice"
KEEP_MUSIC_IS_ASIDE=0; KEEP_MUSIC_ASIDE="/var/lib/evo-music-aside"

# --- no mount under the state dir -----------------------------------------
findmnt() { printf '%s\n' / /var/lib/evo /var/lib/evo/music/USB/stick /var/lib/evo-other; }
keep_music_no_mounts_under /var/lib/evo >/dev/null 2>&1 && bad "mount guard passed with mounts under the path" || ok "mount guard: a mount under /var/lib/evo is a stop"
findmnt() { printf '%s\n' / /var/lib/evo-other /var/lib; }
keep_music_no_mounts_under /var/lib/evo >/dev/null 2>&1 && ok "mount guard: a sibling that shares the prefix is not under it" || bad "mount guard counted /var/lib/evo-other"
unset -f findmnt

# --- the packaged-configuration half ------------------------------------------
CF="$SCRATCH/etc"; mkdir -p "$CF"
printf 'packaged\n' > "$CF/same.conf"; printf 'edited\n' > "$CF/edited.conf"; ln -s "$CF/same.conf" "$CF/link.conf"
m_same="$(md5sum < "$CF/same.conf" | awk '{print $1}')"
dpkg-query() {
    printf ' %s %s\n' "$CF/same.conf" "$m_same"
    printf ' %s %s\n' "$CF/edited.conf" "d41d8cd98f00b204e9800998ecf8427e"
    printf ' %s %s\n' "$CF/gone.conf" "d41d8cd98f00b204e9800998ecf8427e"
    printf ' %s %s\n' "$CF/link.conf" "d41d8cd98f00b204e9800998ecf8427e"
    printf ' %s %s obsolete\n' "$CF/old.conf" "d41d8cd98f00b204e9800998ecf8427e"
    printf ' %s %s\n' "$CF/new.conf" "newconffile"
}
got="$(modified_conffiles pkg | sort | tr '\n' ' ')"
want="$(printf '%s\n' "$CF/edited.conf" "$CF/gone.conf" | sort | tr '\n' ' ')"
if [[ "$got" == "$want" ]]; then
    ok "modified_conffiles: edited and missing files only (not unchanged, symlinked, obsolete or newconffile)"
else
    bad "modified_conffiles: got [$got] want [$want]"
fi
unset -f dpkg-query

PK="$SCRATCH/packaged"; mkdir -p "$PK/etc/sub"
printf 'packaged-edited\n' > "$PK/etc/sub/edited.conf"; chmod 0640 "$PK/etc/sub/edited.conf"
DEST="$SCRATCH/dest"; mkdir -p "$DEST/etc/sub"; printf 'operator\n' > "$DEST/etc/sub/edited.conf"
apply_packaged_conffiles "$PK" "$DEST" >/dev/null 2>&1
if [[ "$(<"$DEST/etc/sub/edited.conf")" == "packaged-edited" && "$(stat -c %a "$DEST/etc/sub/edited.conf")" == "640" ]]; then
    ok "apply_packaged_conffiles: the packaged copy replaces the edit, packaged mode kept"
else
    bad "apply_packaged_conffiles: content or mode wrong"
fi

# --- the dispatch hooks, driven with the host-touching calls stubbed ----------
for fn in keep_music_begin keep_music_set_aside_step keep_music_end_step; do
    body="$(awk -v n="$fn" '$0 ~ "^"n"\\(\\) \\{" {on=1} on{print} on&&/^\}$/{exit}' "$INSTALLER")"
    [[ -n "$body" ]] || { echo "FAIL  could not extract $fn" >&2; exit 1; }
    eval "$body"
done
stop_prior_steward() { :; }
unmount_under_evo_state() { :; }
systemctl() { :; }
mpc() { :; }
findmnt() { printf '%s\n' / /home; }

# set-aside step on a good library: moved, hash recorded, exit 0.
H1="$SCRATCH/h1"; HA1="$SCRATCH/haside1"; mkdir -p "$H1"; mk_library "$H1"
( KEEP_MUSIC=1; KEEP_MUSIC_DIR="$H1/music"; KEEP_MUSIC_ASIDE="$HA1"; KEEP_MUSIC_STATE=fresh
  keep_music_set_aside_step >/dev/null 2>&1; [[ ! -e "$H1/music" && -d "$HA1/tree" && -s "$HA1/pre-hash" ]] ) \
    && ok "set-aside step: the library is aside with its hash, exit 0" || bad "set-aside step did not set the library aside"

# no library at all: exit 1, nothing moved, nothing created.
H2="$SCRATCH/h2"; HA2="$SCRATCH/haside2"; mkdir -p "$H2"
rc=0; ( KEEP_MUSIC=1; KEEP_MUSIC_DIR="$H2/music"; KEEP_MUSIC_ASIDE="$HA2"; KEEP_MUSIC_STATE=fresh
        keep_music_set_aside_step >/dev/null 2>&1 ) || rc=$?
[[ "$rc" -eq 1 && ! -e "$HA2" ]] && ok "set-aside step: no usable hash exits 1 and moves nothing" || bad "set-aside step with no library: rc=$rc"

# a mount left under /var/lib/evo: exit 4, nothing moved.
H3="$SCRATCH/h3"; HA3="$SCRATCH/haside3"; mkdir -p "$H3"; mk_library "$H3"
rc=0; ( findmnt() { printf '%s\n' / /var/lib/evo/music/NAS/share; }
        KEEP_MUSIC=1; KEEP_MUSIC_DIR="$H3/music"; KEEP_MUSIC_ASIDE="$HA3"; KEEP_MUSIC_STATE=fresh
        keep_music_set_aside_step >/dev/null 2>&1 ) || rc=$?
[[ "$rc" -eq 4 && -d "$H3/music" && ! -e "$HA3" ]] && ok "set-aside step: a mount left under /var/lib/evo exits 4 and moves nothing" || bad "set-aside step with a mount: rc=$rc"

# without --keep-music the hooks do nothing, and the end step records the library as gone.
H4="$SCRATCH/h4"; mkdir -p "$H4"; mk_library "$H4"
( KEEP_MUSIC=0; KEEP_MUSIC_DIR="$H4/music"; KEEP_MUSIC_ASIDE="$SCRATCH/haside4"
  keep_music_begin; keep_music_set_aside_step; [[ -d "$H4/music" && ! -e "$SCRATCH/haside4" ]] ) \
    && ok "without --keep-music the begin and set-aside hooks touch nothing" || bad "a hook acted without --keep-music"
( KEEP_MUSIC=0; MUSIC_HASH_CHANGED=false; keep_music_end_step; [[ "$MUSIC_HASH_CHANGED" == "true" ]] ) \
    && ok "without --keep-music the end step records the library as changed (plain reinstall)" || bad "plain reinstall no longer records the library as changed"

# begin: a conflict exits 1; a resume takes the recorded hash.
H5="$SCRATCH/h5"; HA5="$SCRATCH/haside5"; mkdir -p "$H5" "$HA5/tree"; mk_library "$H5"; printf 'abc\n' > "$HA5/pre-hash"; printf 'x\n' > "$HA5/tree/f"
rc=0; ( KEEP_MUSIC=1; KEEP_MUSIC_DIR="$H5/music"; KEEP_MUSIC_ASIDE="$HA5"; keep_music_begin >/dev/null 2>&1 ) || rc=$?
[[ "$rc" -eq 1 ]] && ok "begin: a library aside and files live exits 1" || bad "begin: conflict rc=$rc"
rm -rf "$H5/music"; mkdir -p "$H5/music"
( KEEP_MUSIC=1; KEEP_MUSIC_DIR="$H5/music"; KEEP_MUSIC_ASIDE="$HA5"; MUSIC_HASH_PRE=""
  keep_music_begin >/dev/null 2>&1; [[ "$MUSIC_HASH_PRE" == "abc" && "$KEEP_MUSIC_IS_ASIDE" == "1" ]] ) \
    && ok "begin: a resume takes the hash recorded before the move" || bad "begin: resume did not read the recorded hash"

# --- the scope: every installed package, minus the written skip list ------------
# The package tools are stubbed; the shipped functions run. A package
# outside the old installer baseline (curl) is restored; sudo,
# openssh-server, ifupdown and dhcpcd-base are not, and are not even
# downloaded; neither are the boot, grub and hostname paths.
FIX="$SCRATCH/fix"; WORK_DIR="$SCRATCH/work"; STAGED="$SCRATCH/staged"; CALLS="$SCRATCH/apt.calls"
mkdir -p "$WORK_DIR" "$STAGED"; : > "$CALLS"
EDIT_MD5="d41d8cd98f00b204e9800998ecf8427e"
INSTALLED_PKGS="curl mpd sudo openssh-server ifupdown dhcpcd-base grub-common raspi-boot libfoo1:armhf"
conf_path_for() {   # package -> the one configuration file it ships
    case "$1" in
        grub-common) echo "/etc/grub.d/10_linux" ;;
        raspi-boot)  echo "/boot/firmware/config.txt" ;;
        *)           echo "$SCRATCH/etc/${1%%:*}.conf" ;;
    esac
}
for pkg in $INSTALLED_PKGS; do
    pf="$(conf_path_for "$pkg")"
    mkdir -p "$FIX/${pkg%%:*}$(dirname "$pf")"
    printf 'packaged-%s\n' "${pkg%%:*}" > "$FIX/${pkg%%:*}$pf"
    case "$pf" in "$SCRATCH"/*) mkdir -p "$(dirname "$pf")"; printf 'operator-%s\n' "$pkg" > "$pf" ;; esac
done
dpkg-query() {
    local fmt="" pkg=""
    while [[ $# -gt 0 ]]; do case "$1" in -W) ;; -f=*) fmt="${1#-f=}" ;; -f) shift; fmt="$1" ;; *) pkg="$1" ;; esac; shift; done
    case "$fmt" in
        *Status-Status*) for p in $INSTALLED_PKGS; do printf 'installed %s\n' "$p"; done; printf 'config-files %s\n' removed-pkg ;;
        *Conffiles*)     printf ' %s %s\n' "$(conf_path_for "$pkg")" "$EDIT_MD5" ;;
        *Version*)       printf '1.0' ;;
    esac
}
apt-get() {   # apt-get -qq -o X download PKG[=VER]
    local last="${*: -1}"; printf '%s\n' "$last" >> "$CALLS"
    local name="${last%%=*}"; name="${name%%:*}"
    : > "./${name}.deb"
}
dpkg-deb() {  # dpkg-deb --fsys-tarfile X.deb
    local name; name="$(basename "$2" .deb)"
    tar -C "$FIX/$name" -c .
}
stage_packaged_conffiles "$STAGED" >/dev/null 2>&1 && rc=0 || rc=$?
staged_list="$(cd "$STAGED" && find . -type f | sort | tr '\n' ' ')"
[[ "$rc" -eq 0 ]] && ok "stage: runs to the end over the stubbed package set" || bad "stage failed (rc=$rc)"
for pkg in curl mpd libfoo1; do
    if [[ -f "$STAGED$(conf_path_for "$pkg")" && "$(<"$STAGED$(conf_path_for "$pkg")")" == "packaged-$pkg" ]]; then
        ok "restored: $pkg (outside the old installer baseline: $([[ $pkg == mpd ]] && echo no || echo yes))"
    else
        bad "not restored: $pkg ($staged_list)"
    fi
done
for pkg in sudo openssh-server ifupdown dhcpcd-base; do
    if [[ ! -e "$STAGED$(conf_path_for "$pkg")" ]] && ! grep -qx "$pkg" "$CALLS"; then
        ok "not restored, not even downloaded: $pkg"
    else
        bad "$pkg was staged or downloaded"
    fi
done
for pkg in grub-common raspi-boot; do
    if [[ ! -e "$STAGED$(conf_path_for "$pkg")" ]]; then
        ok "not restored (path skip): $(conf_path_for "$pkg")"
    else
        bad "a skipped path was staged: $(conf_path_for "$pkg")"
    fi
done
if ! grep -qx 'removed-pkg' "$CALLS"; then ok "a package that is not installed (config-files only) is not touched"; else bad "a removed package was downloaded"; fi
for must in sudo openssh-server ifupdown; do
    case " $KEEP_CONF_SKIP_PACKAGES " in *" $must "*) ok "skip list names $must" ;; *) bad "skip list lost $must" ;; esac
done
for must in "/boot/x" "/etc/default/grub" "/etc/grub.d/00_header" "/etc/hostname"; do
    keep_conf_path_skipped "$must" && ok "path skipped: $must" || bad "path not skipped: $must"
done
keep_conf_path_skipped "/etc/mpd.conf" && bad "/etc/mpd.conf is skipped" || ok "path not skipped: /etc/mpd.conf"
unset -f dpkg-query apt-get dpkg-deb

# --- order of the steps, read from the shipped dispatch -----------------------
# One install path serves both reinstalls; the keep-music work is three
# hooks that act only under --keep-music.
BRANCH="$(awk '/^    reinstall\)$/{on=1} on{print} on&&/^        ;;$/{exit}' "$INSTALLER")"
# Position of a token as line*1000+column, so two calls on one line are
# ordered by where they stand on it. Empty when absent.
line_of() { awk -v t="$1" '{ i = index($0, t); if (i) { print NR * 1000 + i; exit } }' <<<"$BRANCH"; }
l_begin="$(line_of 'keep_music_begin')"
l_vanilla="$(line_of 'vanilla_prepare')"
l_take="$(line_of 'keep_music_set_aside_step')"
l_wipe="$(line_of 'wipe_full ;')"
l_conf="$(line_of 'apply_packaged_conffiles')"
l_place="$(line_of 'place_opt_evo')"
l_boot="$(line_of 'invoke_bootstrap_placement')"
l_verify="$(line_of 'verify_post_condition')"
l_end="$(line_of 'keep_music_end_step')"
if [[ -n "$l_begin" && -n "$l_vanilla" && -n "$l_take" && -n "$l_wipe" && -n "$l_place" && -n "$l_boot" && -n "$l_verify" && -n "$l_end" ]] \
    && (( l_begin < l_vanilla && l_vanilla < l_take && l_take < l_wipe && l_wipe < l_place && l_place < l_boot && l_boot < l_verify && l_verify < l_end )); then
    ok "order: check, network prep, set aside, wipe, place, bootstrap (boot piece), verify, put back"
else
    bad "order of steps is wrong (begin=$l_begin vanilla=$l_vanilla take=$l_take wipe=$l_wipe place=$l_place boot=$l_boot verify=$l_verify end=$l_end)"
fi
[[ -n "$l_wipe" && -n "$l_conf" && -n "$l_place" ]] && (( l_wipe < l_conf && l_conf < l_place )) && ok "the packaged configuration is applied right after the wipe" || bad "apply_packaged_conffiles is not after the wipe"
if [[ "$(grep -cF 'invoke_bootstrap_placement ; write_installed_record ;' <<<"$BRANCH")" -eq 1 ]]; then
    ok "the reinstall has one install sequence (the keep run does not fork it)"
else
    bad "the reinstall has more than one install sequence"
fi

# Inside the set-aside step: stop, unmount, guard, then hash and move.
STEP="$(awk '/^keep_music_set_aside_step\(\) \{/{on=1} on{print} on&&/^\}$/{exit}' "$INSTALLER")"
sl() { awk -v t="$1" '{ i = index($0, t); if (i) { print NR * 1000 + i; exit } }' <<<"$STEP"; }
s_stop="$(sl 'stop_prior_steward')"; s_umount="$(sl 'unmount_under_evo_state')"; s_guard="$(sl 'keep_music_no_mounts_under')"; s_take="$(sl 'keep_music_take_aside')"
if [[ -n "$s_stop" && -n "$s_umount" && -n "$s_guard" && -n "$s_take" ]] && (( s_stop < s_umount && s_umount < s_guard && s_guard < s_take )); then
    ok "set-aside step: stop, unmount, mount guard, then hash and move"
else
    bad "set-aside step order wrong (stop=$s_stop umount=$s_umount guard=$s_guard take=$s_take)"
fi

# Network work comes before anything is removed.
VP="$(awk '/^vanilla_prepare\(\) \{/{on=1} on{print} on&&/^\}$/{exit}' "$INSTALLER")"
if grep -q 'apt-get update' <<<"$VP" && grep -q 'upgrade' <<<"$VP" && grep -q 'stage_packaged_conffiles' <<<"$VP" \
    && ! grep -qE 'wipe_|rm -rf|keep_music_set_aside' <<<"$VP"; then
    ok "vanilla_prepare: update, upgrade, stage packaged copies; removes nothing"
else
    bad "vanilla_prepare removes something or lacks a step"
fi

# The record is never removed recursively, and nothing deletes the aside tree.
if grep -nE 'rm +(-[a-zA-Z]*r[a-zA-Z]*f?|-[a-zA-Z]*f[a-zA-Z]*r)[^#]*(KEEP_MUSIC_ASIDE|aside)' "$INSTALLER" >/dev/null; then
    bad "a recursive rm names the aside path"
else
    ok "no recursive rm names the aside path"
fi
case "$(grep -m1 '^KEEP_MUSIC_ASIDE=' "$INSTALLER")" in
    'KEEP_MUSIC_ASIDE="/var/lib/evo-music-aside"') ok "the aside path is a fixed constant outside /var/lib/evo/" ;;
    *) bad "KEEP_MUSIC_ASIDE is not the fixed constant" ;;
esac
if grep -q 'KEEP_MUSIC_ASIDE="\${' "$INSTALLER"; then bad "the aside path takes an environment override"; else ok "the aside path has no environment override"; fi

# The run is gated on the hash: a diverged or missing hash is exit 5.
GATE="$(grep -n 'KEEP_MUSIC}" == "1" ]]; then$' "$INSTALLER" | tail -1 | cut -d: -f1)"
if [[ -n "$GATE" ]] && sed -n "$((GATE-1)),$((GATE+2))p" "$INSTALLER" | grep -q 'MUSIC_HASH_PRESERVED}" != "true" ]]; then POST_OK=0'; then
    ok "POST_OK is zero (exit 5) unless MUSIC_HASH_PRESERVED is true in the keep run"
else
    bad "the keep run is not gated on MUSIC_HASH_PRESERVED"
fi

# --- a refusal leaves the box untouched ------------------------------------------
# The housekeeping (stop mpd, strip the evo include from mpd.conf, remove
# the evo asound.conf and drop-ins) changes the host. It runs only after
# the bundle has been fetched, extracted and shown complete.
#
# Structure, read from the shipped script:
HK_DEF="$(grep -n '^preflight_housekeeping() {' "$INSTALLER" | cut -d: -f1)"
HK_BANNER="$(grep -n 'echo "\[pre-flight\] housekeeping' "$INSTALLER" | cut -d: -f1)"
HK_END="$(awk -v s="$HK_DEF" 'NR>s && /^}$/ {print NR; exit}' "$INSTALLER")"
if [[ -n "$HK_DEF" && -n "$HK_BANNER" && -n "$HK_END" ]] && (( HK_BANNER > HK_DEF && HK_BANNER < HK_END )) \
    && [[ "$(grep -c 'echo "\[pre-flight\] housekeeping' "$INSTALLER")" -eq 1 ]]; then
    ok "the housekeeping lives in one function; no top-level block runs it before the dispatch"
else
    bad "the housekeeping is not confined to preflight_housekeeping (def=$HK_DEF banner=$HK_BANNER end=$HK_END)"
fi
for mode in install reinstall wipe-config wipe-user-data; do
    MB="$(awk -v m="$mode" '$0 ~ "^    "m"\\)$" {on=1} on{print} on&&/^        ;;$/{exit}' "$INSTALLER")"
    ext="$(awk '{ i = index($0, "extract_bundle"); if (i) { print NR*1000+i; exit } }' <<<"$MB")"
    hk="$(awk '{ i = index($0, "preflight_housekeeping"); if (i) { print NR*1000+i; exit } }' <<<"$MB")"
    if [[ "$mode" == "reinstall" ]]; then
        # reinstall: the pure refusals (the library check), then the network work, then the housekeeping inside vanilla_prepare
        kb="$(awk '{ i = index($0, "keep_music_begin"); if (i) { print NR*1000+i; exit } }' <<<"$MB")"
        vp="$(awk '{ i = index($0, "vanilla_prepare"); if (i) { print NR*1000+i; exit } }' <<<"$MB")"
        [[ -n "$ext" && -n "$kb" && -n "$vp" && -z "$hk" ]] && (( ext < kb && kb < vp )) \
            && ok "reinstall: extract, then the library check, then vanilla_prepare; the housekeeping is not in the dispatch" \
            || bad "reinstall: order wrong (extract=$ext begin=$kb vanilla=$vp housekeeping-in-dispatch=$hk)"
    else
        [[ -n "$ext" && -n "$hk" ]] && (( ext < hk )) \
            && ok "$mode: the housekeeping runs after extract_bundle" \
            || bad "$mode: the housekeeping does not follow extract_bundle (extract=$ext housekeeping=$hk)"
    fi
done
VP_BODY="$(awk '/^vanilla_prepare\(\) \{/{on=1} on{print} on&&/^\}$/{exit}' "$INSTALLER")"
vl() { awk -v t="$1" '{ i = index($0, t); if (i) { print NR*1000+i; exit } }' <<<"$VP_BODY"; }
v_upd="$(vl 'apt-get update')"; v_stage="$(vl 'stage_packaged_conffiles')"; v_hk="$(vl 'preflight_housekeeping')"; v_ens="$(vl 'ensure_system_packages')"
if [[ -n "$v_upd" && -n "$v_stage" && -n "$v_hk" && -n "$v_ens" ]] && (( v_upd < v_stage && v_stage < v_hk && v_hk < v_ens )); then
    ok "vanilla_prepare: update, upgrade, stage the packaged copies, then the housekeeping, then the packages"
else
    bad "vanilla_prepare order wrong (update=$v_upd stage=$v_stage housekeeping=$v_hk packages=$v_ens)"
fi

# End to end, where unprivileged user namespaces exist: the whole installer
# against a signed bundle that carries no checker (the refusal seen on a
# box). Root is mapped onto this user, so a regression cannot touch the
# host's /etc. Every mode must exit 4 and print neither the housekeeping
# banner nor any of its actions.
if ! command -v unshare >/dev/null 2>&1 || ! unshare -Ur true >/dev/null 2>&1 || ! command -v openssl >/dev/null 2>&1; then
    echo "SKIP  unprivileged user namespaces or openssl not available; end-to-end refusal not run"
else
    case "$(uname -m)" in
        x86_64)  E2E_ARCH="x86_64-unknown-linux-gnu" ;;
        aarch64) E2E_ARCH="aarch64-unknown-linux-gnu" ;;
        armv7l)  E2E_ARCH="armv7-unknown-linux-gnueabihf" ;;
        *)       E2E_ARCH="" ;;
    esac
    if [[ -z "$E2E_ARCH" ]]; then
        echo "SKIP  architecture $(uname -m) not mapped; end-to-end refusal not run"
    else
        EKEY="$SCRATCH/e2e-key.pem"; EPUB="$SCRATCH/e2e-pub.pem"; ESRV="$SCRATCH/e2e-srv"; ETREE="$SCRATCH/e2e-tree"
        openssl genpkey -algorithm ed25519 -out "$EKEY" >/dev/null 2>&1
        openssl pkey -in "$EKEY" -pubout -out "$EPUB" >/dev/null 2>&1
        mkdir -p "$ESRV" "$ETREE/bin"; printf 'x\n' > "$ETREE/bin/evo-device-audio"; chmod 0755 "$ETREE/bin/evo-device-audio"
        printf 'schema = 1\n' > "$ETREE/bundle-manifest.toml"   # passes the two checks before the checker
        tar -C "$ETREE" --owner=0 --group=0 --numeric-owner -czf "$ESRV/evo-device-audio-${E2E_ARCH}-e2e.tar.gz" .
        openssl pkeyutl -sign -inkey "$EKEY" -rawin -in "$ESRV/evo-device-audio-${E2E_ARCH}-e2e.tar.gz" -out "$ESRV/evo-device-audio-${E2E_ARCH}-e2e.tar.gz.sig"
        e2e_run() {
            local out rc=0
            out="$(env EVO_INSTALL_ALLOW_GENERIC_HOSTNAME=1 EVO_SERVICE_USER="$(id -un)" EVO_BUNDLE_VERSION=e2e \
                EVO_BUNDLE_URL_BASE="file://$ESRV" EVO_BUNDLE_TRUST_ROOT_PEM="$(cat "$EPUB")" \
                unshare -Ur bash "$INSTALLER" "$@" 2>&1)" || rc=$?
            printf '%s\nINSTALLER_RC=%s\n' "$out" "$rc"
        }
        for args in "--mode=install" "--mode=reinstall" "--mode=reinstall --keep-music" "--mode=wipe-config" "--mode=wipe-user-data"; do
            # shellcheck disable=SC2086
            out="$(e2e_run $args)"; rc="$(sed -n 's/^INSTALLER_RC=\([0-9]*\)$/\1/p' <<<"$out" | tail -1)"
            if [[ "$rc" == "4" ]] \
                && grep -q 'carries no dist/scripts/check-staged-tree.sh' <<<"$out" \
                && grep -q 'nothing has been removed from this box' <<<"$out" \
                && ! grep -qE 'pre-flight\] housekeeping|stopped mpd|stripped prior evo|removed prior evo' <<<"$out"; then
                ok "end to end, $args: a refusal at extract exits 4 and ran no housekeeping"
            else
                bad "end to end, $args: rc=$rc; $(tail -6 <<<"$out")"
            fi
        done
    fi
fi

# --- the default bundle is the cut's release, not the Latest pointer --------------
DEF_LINE="$(grep -m1 '^EVO_BUNDLE_URL_BASE=' "$INSTALLER")"
if [[ "$DEF_LINE" == 'EVO_BUNDLE_URL_BASE="${EVO_BUNDLE_URL_BASE:-https://github.com/foonerd/evo-device-audio-artefacts/releases/download/'*'}"' ]] \
    && ! grep -q 'releases/latest' <<<"$DEF_LINE" \
    && [[ "$(grep -m1 '^EVO_BUNDLE_VERSION=' "$INSTALLER")" == 'EVO_BUNDLE_VERSION="${EVO_BUNDLE_VERSION:-0.1.13}"' ]]; then
    ok "the default bundle names a release by tag, not Latest; the bundle version default is unchanged"
else
    bad "the default bundle line is wrong: $DEF_LINE"
fi
# The tag in the shipped default is the cut this tree is: v + CUT_VERSION,
# in the installer and in INSTALL.md. Written by scripts/release/
# set-cut-version.sh, never by hand; a stale tag fails here.
CUT_FILE="$(dirname "$DOC")/CUT_VERSION"
CUT_V="$(tr -d '[:space:]' < "$CUT_FILE")"
WANT="https://github.com/foonerd/evo-device-audio-artefacts/releases/download/v${CUT_V}"
if [[ -n "$CUT_V" && "$DEF_LINE" == 'EVO_BUNDLE_URL_BASE="${EVO_BUNDLE_URL_BASE:-'"${WANT}"'}"' ]]; then
    ok "the installer default is the release of this cut (v${CUT_V})"
else
    bad "the installer default is not ${WANT}: $DEF_LINE"
fi
if [[ "$(grep -o 'evo-device-audio-artefacts/releases/download/v[0-9][0-9.]*' "$DOC" | sort -u)" == "evo-device-audio-artefacts/releases/download/v${CUT_V}" ]]; then
    ok "INSTALL.md names the same release (v${CUT_V})"
else
    bad "INSTALL.md names a different release than CUT_VERSION (${CUT_V})"
fi
if grep -qE 'EVO_BUNDLE_URL_BASE=' "$DOC"; then
    ok "INSTALL.md names the variable only as a pin for another cut"
fi

# --- the operator table and the installer say the same -----------------------------
if grep -q '^| `reinstall --keep-music`' "$DOC" && grep -q -- '--mode=reinstall --keep-music' "$DOC"; then
    ok "INSTALL.md has the reinstall --keep-music row and command"
else
    bad "INSTALL.md lacks the reinstall --keep-music row"
fi

echo ""
echo "reinstall-keep-music.test.sh: $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
