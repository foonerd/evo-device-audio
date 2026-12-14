#!/usr/bin/env bash
# installer-journal-scan.test.sh — what evo-install.sh counts as a steward
# journal failure after the steward starts.
#
# The class this exists for: the post-condition counted every steward journal
# line that matched fail(ed|ure)?. The artwork hash pass (playback.mpd)
# writes a notice for an attempt it retries by itself, and that notice carries
# a structured `failed=<n>` field. It appears once per steward start on a box
# that is serving, and it failed the first install of v0.1.13.6 (exit 5, no
# banner). The same pass writes a verdict line when every retry is used; that
# line has no `fail` word, so the word match never saw it.
#
# Now steward_journal_defects:
#   - does not count the retry notice (matched by its whole message);
#   - counts the give-up line;
#   - counts every other line that says fail, failed or failure, including
#     `mpd listallinfo failed` and a line that only looks like the notice.
#
# The shipped function is extracted from evo-install.sh at test time, and the
# call site is pinned, so the test cannot pass on a copy of the predicate.
#
# The two artwork lines below are the exact lines the box printed (journalctl
# short format, tracing at warn).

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
FN="$(extract_fn steward_journal_defects)"
if [[ -z "$FN" ]]; then
    echo "FAIL  steward_journal_defects is not in $INSTALLER" >&2
    exit 1
fi
eval "$FN"

P='Dec 12 19:50:08 evo-host evo-device-audio[188455]:'
RETRY="$P 2026-12-12T19:50:08.189378Z  WARN artwork hash pass abandoned: the local art tier did not answer; will retry attempt=0 failed=5"
RETRY2="$P 2026-12-12T19:50:23.201114Z  WARN artwork hash pass abandoned: the local art tier did not answer; will retry attempt=1 failed=1"
GIVEUP="$P 2026-12-12T19:54:23.512840Z  WARN artwork hash pass gave up after its retries; rows without a hash fall back to artwork_url until the next scan"
LISTALL="$P 2026-12-12T21:20:41.007712Z  WARN works aggregate refresh: mpd listallinfo failed; keeping prior cache plugin=\"org.evoframework.playback.mpd\" error=timeout: read_response after 3s"
LOOKALIKE="$P 2026-12-12T19:50:09.000001Z  WARN artwork hash pass abandoned: the disk is full; will not retry attempt=0 failed=5"
OTHERFAIL="$P 2026-12-12T19:50:10.000002Z ERROR plugin load failed plugin=\"org.evoframework.network\" error=boom"
TRANSIENT="$P 2026-12-12T19:50:11.000003Z  WARN TheAudioDB artist bio transient; skipping plugin=\"org.evoframework.metadata.online\" provider=\"theaudiodb\" entity=Abba"

count() { printf '%s\n' "$@" | steward_journal_defects | grep -c . || true; }
lines() { printf '%s\n' "$@" | steward_journal_defects; }

# ---- the two lines the order names --------------------------------------
n="$(count "$RETRY")"
[[ "$n" == "0" ]] && pass "the retry notice (attempt=0 failed=5, will retry) counts 0" \
    || fail "the retry notice counted $n, want 0"

n="$(count "$GIVEUP")"
[[ "$n" == "1" ]] && pass "the give-up line counts 1" \
    || fail "the give-up line counted $n, want 1"

# ---- both together: only the verdict counts ------------------------------
n="$(count "$RETRY" "$GIVEUP")"
[[ "$n" == "1" ]] && pass "retry notice + give-up line count 1 together" \
    || fail "retry notice + give-up line counted $n, want 1"
[[ "$(lines "$RETRY" "$GIVEUP")" == "$GIVEUP" ]] \
    && pass "the one that counts is the give-up line" \
    || fail "the counted line is not the give-up line"

# ---- the notice at every attempt, a full retry run -----------------------
n="$(count "$RETRY" "$RETRY2" "$RETRY" "$RETRY2")"
[[ "$n" == "0" ]] && pass "retry notices at any attempt or failed= value count 0" \
    || fail "retry notices counted $n, want 0"

# ---- nothing else is subtracted ------------------------------------------
n="$(count "$LISTALL")"
[[ "$n" == "1" ]] && pass "mpd listallinfo failed still counts 1 (not this row)" \
    || fail "mpd listallinfo failed counted $n, want 1"

n="$(count "$LOOKALIKE")"
[[ "$n" == "1" ]] && pass "a line that only looks like the notice still counts 1" \
    || fail "the look-alike counted $n, want 1"

n="$(count "$OTHERFAIL")"
[[ "$n" == "1" ]] && pass "an ordinary failed line still counts 1" \
    || fail "an ordinary failed line counted $n, want 1"

n="$(count "$RETRY" "$LISTALL" "$OTHERFAIL" "$GIVEUP" "$LOOKALIKE")"
[[ "$n" == "4" ]] && pass "a mixed journal counts the four real ones, not the notice" \
    || fail "the mixed journal counted $n, want 4"

# ---- a clean journal ------------------------------------------------------
n="$(count "$TRANSIENT")"
[[ "$n" == "0" ]] && pass "a provider transient with no fail word counts 0" \
    || fail "a provider transient counted $n, want 0"

if printf '' | steward_journal_defects >/dev/null; then
    pass "an empty journal is not an error under set -e -o pipefail"
else
    fail "an empty journal returned non-zero"
fi

# ---- the call site --------------------------------------------------------
# The post-condition must read the steward journal through the function.
site="$(grep -n -A1 'fail_evo=\$(journalctl -u evo' "$INSTALLER" || true)"
if grep -q 'steward_journal_defects' <<<"$site"; then
    pass "the steward journal scan calls steward_journal_defects"
else
    fail "the steward journal scan does not call steward_journal_defects"
fi
if grep -qE "journalctl -u evo .*\| *grep -iE 'fail\(ed\|ure\)\?" "$INSTALLER"; then
    fail "an inline fail(ed|ure)? grep on the steward journal is still in the installer"
else
    pass "no inline fail(ed|ure)? grep on the steward journal is left in the installer"
fi

echo "summary: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
