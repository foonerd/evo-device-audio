#!/usr/bin/env bash
# installer-journal-last.test.sh — evo-install.sh reads the steward and mpd
# journals last, after every other check and before the verdict.
#
# The class this exists for: the steward keeps writing for some seconds after
# it has admitted its plugins (a plugin's first discovery sweep logs when its
# own deadline ends), and the checks that follow admission take seconds of
# their own. The journal used to be read straight after admission, so a
# failure line written in that gap was in the journal before the banner and
# was not in the count: the banner printed `journal fail hits: 0` over a
# journal that already held one.
#
# This test pins the position, not the predicate:
#   - one call to verify_steward_journal, after every other check and after
#     the music-library comparison, and before the evidence, the verdict and
#     the banner;
#   - the journals are read there and nowhere else, and verify_post_condition
#     no longer reads them;
#   - the lookback is still 60 seconds, and the read does not sleep;
#   - the extracted function still counts through the shipped predicates.
#
# The predicate itself is pinned in installer-journal-scan.test.sh and
# mpd-journal-classifier.test.sh.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
INSTALLER="${EVO_TEST_INSTALLER:-$REPO_ROOT/dist/scripts/evo-install.sh}"

PASS=0
FAIL=0
pass() { echo "PASS  $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }

extract_fn() {
    awk -v f="$1" '$0 ~ "^" f "\\(\\) \\{$" { on = 1 } on { print } on && /^\}$/ { exit }' "$INSTALLER"
}

# Line numbers of the places that CALL $1: not its definition, not a comment.
call_lines() {
    { grep -nE "(^|[^A-Za-z0-9_])$1($|[^A-Za-z0-9_(])" "$INSTALLER" \
        | grep -vE "^[0-9]+:[[:space:]]*#" \
        | grep -vE "^[0-9]+:$1\(\) \{" \
        | cut -d: -f1; } || true
}

# Line number of the first line matching the fixed string $1.
line_of() {
    grep -nF -e "$1" "$INSTALLER" | head -1 | cut -d: -f1
}

# ---- one call ---------------------------------------------------------------
calls="$(call_lines verify_steward_journal)"
n_calls="$(printf '%s' "$calls" | grep -c . || true)"
if [[ "$n_calls" == "1" ]]; then
    pass "verify_steward_journal is called exactly once"
else
    fail "verify_steward_journal is called $n_calls times, want 1"
fi
journal_call="$(printf '%s\n' "$calls" | head -1)"

# ---- after every other check ------------------------------------------------
if [[ -n "$journal_call" ]]; then
    for check in \
        start_operator_surface \
        verify_post_condition \
        verify_music_hashes_preserved \
        verify_pcm_playback \
        verify_smb_netbios_matches_hostname \
        verify_lan_discovery_daemons_up \
        verify_storage_usb_provisioning \
        verify_operator_surface; do
        late="$(call_lines "$check" | awk -v j="$journal_call" '$1 > j' | head -1)"
        if [[ -z "$(call_lines "$check")" ]]; then
            fail "$check is never called (the test cannot place the journal read after it)"
        elif [[ -n "$late" ]]; then
            fail "$check is called at line $late, after the journal read at line $journal_call"
        else
            pass "the journal read comes after $check"
        fi
    done

    # ---- before the evidence, the verdict and the banner --------------------
    # The strings below are text to find in the installer, not expansions.
    # shellcheck disable=SC2016
    banner="$(line_of 'echo "=== evo-install.sh ${MODE} complete ==="')"
    verdict="$(line_of 'if [[ "${JOURNAL_FAIL_COUNT}" -gt 0 ]]; then POST_OK=0; fi')"
    printed="$(line_of 'echo "  journal fail hits:     ${JOURNAL_FAIL_COUNT}"')"
    evidence="$(grep -nE '^emit_evidence$' "$INSTALLER" | head -1 | cut -d: -f1)"
    for pair in "the banner:$banner" "the verdict on the count:$verdict" \
        "the printed count:$printed" "the evidence record:$evidence"; do
        what="${pair%%:*}"
        at="${pair##*:}"
        if [[ -z "$at" ]]; then
            fail "could not find $what in the installer"
        elif [[ "$journal_call" -lt "$at" ]]; then
            pass "the journal read comes before $what"
        else
            fail "the journal read (line $journal_call) is not before $what (line $at)"
        fi
    done
else
    fail "no call to verify_steward_journal: the journals are not read last"
fi

# ---- read there and nowhere else -------------------------------------------
fn="$(extract_fn verify_steward_journal)"
post="$(extract_fn verify_post_condition)"
if [[ -z "$fn" ]]; then
    fail "verify_steward_journal is not defined in $INSTALLER"
fi
if grep -qE 'journalctl -u (evo|mpd)|steward_journal_defects|mpd_journal_defects' <<<"$post"; then
    fail "verify_post_condition still reads the steward or mpd journal"
else
    pass "verify_post_condition no longer reads the steward or mpd journal"
fi
uses="$(grep -cE '\| *steward_journal_defects' "$INSTALLER" || true)"
if [[ "$uses" == "1" ]] && grep -qE '\| *steward_journal_defects' <<<"$fn"; then
    pass "the steward journal is read once, inside verify_steward_journal"
else
    fail "steward_journal_defects is piped to $uses time(s); want one, inside verify_steward_journal"
fi

# ---- the lookback and the wait ---------------------------------------------
n_since="$(grep -c -- '--since "60 seconds ago"' <<<"$fn" || true)"
if [[ "$n_since" == "2" ]]; then
    pass "both journals are still read with a 60-second lookback"
else
    fail "verify_steward_journal has $n_since 60-second reads, want 2 (evo and mpd)"
fi
if grep -qE '(^|[^A-Za-z0-9_])sleep([^A-Za-z0-9_]|$)' <<<"$(sed '/^[[:space:]]*#/d' <<<"$fn")"; then
    fail "verify_steward_journal sleeps"
else
    pass "verify_steward_journal does not sleep"
fi

# ---- the extracted function counts through the shipped predicates ----------
if [[ -n "$fn" ]]; then
    JOURNAL_FAIL_HITS=""
    JOURNAL_FAIL_COUNT=0
    eval "$(extract_fn steward_journal_defects)"
    eval "$(extract_fn mpd_journal_defects)"
    eval "$fn"

    RETRY='Dec 13 11:46:48 host evo-device-audio[1]: 2026-12-13T11:46:48.431797Z  WARN artwork hash pass abandoned: the local art tier did not answer; will retry attempt=0 failed=5'
    SWEEP='Dec 13 11:47:05 host evo-device-audio[2]: 2026-12-13T11:47:05.717820Z  WARN initial discovery sweep failed; background task will retry on cadence plugin="org.evoframework.network.shares"'
    SEEN_FILE="$(mktemp)"
    trap 'rm -f "$SEEN_FILE"' EXIT
    EVO_J=""
    # A journalctl that records how it was asked and answers per unit. It
    # writes to a file: the reads run in command substitutions, so a variable
    # set here would not reach the test.
    journalctl() {
        printf '%s\n' "$*" >>"$SEEN_FILE"
        case "$*" in
            *"-u evo"*) printf '%s\n' "$EVO_J" ;;
            *) : ;;
        esac
    }

    EVO_J="$RETRY"
    verify_steward_journal
    if [[ "$JOURNAL_FAIL_COUNT" == "0" ]]; then
        pass "the retry notice alone counts 0"
    else
        fail "the retry notice alone counted $JOURNAL_FAIL_COUNT, want 0"
    fi

    EVO_J="$(printf '%s\n%s' "$RETRY" "$SWEEP")"
    verify_steward_journal
    if [[ "$JOURNAL_FAIL_COUNT" == "1" ]] && grep -q 'initial discovery sweep failed' <<<"$JOURNAL_FAIL_HITS"; then
        pass "a failure line that is in the journal when it is read is counted"
    else
        fail "the sweep failure line counted $JOURNAL_FAIL_COUNT, want 1"
    fi

    EVO_J=""
    verify_steward_journal
    if [[ "$JOURNAL_FAIL_COUNT" == "0" && -z "$JOURNAL_FAIL_HITS" ]]; then
        pass "an empty journal counts 0 and leaves no hits"
    else
        fail "an empty journal counted $JOURNAL_FAIL_COUNT"
    fi

    SEEN_ARGS="$(cat "$SEEN_FILE")"
    if grep -q -- '-u evo --since 60 seconds ago' <<<"$SEEN_ARGS" \
        && grep -q -- '-u mpd --since 60 seconds ago' <<<"$SEEN_ARGS"; then
        pass "journalctl was asked for the evo and mpd units with the 60-second lookback"
    else
        fail "journalctl was not asked for both units with the 60-second lookback: $SEEN_ARGS"
    fi
fi

echo "summary: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
