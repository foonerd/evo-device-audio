#!/usr/bin/env bash
# installer-admission-and-catalogue.test.sh — how evo-install.sh reads
# admission and the catalogue source after the steward starts.
#
# The class this exists for: the post-condition read both from the journal.
# Admission failures were counted with `^skipping plugin: admission failed$`
# over a 60-second window, a shape the steward does not write (it writes
# `skipping plugin <name>: admission failed (<reason>)`), so the count sat at
# zero whatever happened. The catalogue source was a grep for a `catalogue
# loaded` line at a level the default log filter hides, so the banner said
# `unknown`. Neither was evidence.
#
# Now:
#   - admission is plugin_admission_verdict, run on the journal of the one
#     steward invocation and the plugin sockets, for each plugin the bundle
#     shipped;
#   - the catalogue source is the steward's own describe_capabilities answer
#     over its client socket, asked by the installer as root, and the install
#     stops if the socket cannot be read. There is no journal fallback.
#
# The shipped functions are extracted from evo-install.sh at test time.
# journalctl and evo-plugin-tool are stubbed on PATH / by variable, so the
# arguments they receive are asserted too.

# The shipped functions read these after eval; shellcheck cannot see that.
# shellcheck disable=SC2034
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
INSTALLER="$REPO_ROOT/dist/scripts/evo-install.sh"
VERDICT_LIB="$REPO_ROOT/dist/scripts/lib/plugin-admission-verdict.sh"

PASS=0
FAIL=0
pass() { echo "PASS  $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }

WORK="$(mktemp -d)"
cleanup() { rm -rf "${WORK:?}"; }
trap cleanup EXIT

extract_fn() {
    awk -v f="$1" '$0 ~ "^" f "\\(\\) \\{$" { on = 1 } on { print } on && /^\}$/ { exit }' "$INSTALLER"
}
FN_NAMES="$(extract_fn expected_plugin_names_from_stage)"
FN_ADMIT="$(extract_fn verify_plugin_admission)"
FN_CAT="$(extract_fn read_catalogue_source)"
for f in "$FN_NAMES" "$FN_ADMIT" "$FN_CAT"; do
    if [[ -z "$f" ]]; then
        echo "FAIL  could not extract a shipped function from $INSTALLER" >&2
        exit 1
    fi
done

# ---- admission ----------------------------------------------------------
STAGE="$WORK/stage"
mkdir -p "$STAGE/dist/scripts/lib" "$STAGE/plugins"
cp "$VERDICT_LIB" "$STAGE/dist/scripts/lib/"
SHIPPED=(org.evoframework.alarm org.evoframework.network org.evoframework.storage.usb)
for p in "${SHIPPED[@]}"; do
    mkdir -p "$STAGE/plugins/$p"
    : > "$STAGE/plugins/$p/manifest.toml"
    : > "$STAGE/plugins/$p/plugin.bin"
done
# A dist-only tree (no wire binary) is not a shipped plugin.
mkdir -p "$STAGE/plugins/org.evoframework.network.shares/dist"
: > "$STAGE/plugins/org.evoframework.network.shares/manifest.toml"

STUBS="$WORK/stubs"
mkdir -p "$STUBS"
RUN="$WORK/run"
mkdir -p "$RUN"

# journalctl: prints $JOURNAL_TEXT, records its arguments.
cat > "$STUBS/journalctl" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${JOURNAL_ARGS_FILE:?}"
printf '%s' "${JOURNAL_TEXT:-}"
EOF
chmod +x "$STUBS/journalctl"

admit() {
    # admit <invocation-id> <journal text> <socket names...>
    local inv="$1" text="$2"; shift 2
    local s
    rm -f "$RUN"/*.sock
    for s in "$@"; do : > "$RUN/$s.sock"; done
    : > "$WORK/jargs"
    (
        set +e
        PATH="$STUBS:$PATH"
        STAGE_DIR="$STAGE"
        STEWARD_INVOCATION_ID="$inv"
        EVO_PLUGINS_RUN_DIR="$RUN"
        JOURNAL_TEXT="$text"
        JOURNAL_ARGS_FILE="$WORK/jargs"
        export JOURNAL_TEXT JOURNAL_ARGS_FILE EVO_PLUGINS_RUN_DIR
        eval "$FN_NAMES"
        eval "$FN_ADMIT"
        verify_plugin_admission
        echo "ADMISSION_FAILURES=$ADMISSION_FAILURES"
    ) 2>&1
}

out="$(admit abc123 '' "${SHIPPED[@]}")"
if grep -qx 'ADMISSION_FAILURES=0' <<<"$out"; then
    pass "all three shipped plugins have sockets and no refusal → 0 failures"
else
    fail "healthy admission: $out"
fi
if grep -q '_SYSTEMD_INVOCATION_ID=abc123' "$WORK/jargs" && ! grep -q -- '--since' "$WORK/jargs"; then
    pass "the journal is read for the steward invocation, not a time window"
else
    fail "journalctl was called with: $(cat "$WORK/jargs")"
fi

# The refusal the steward writes (verbatim shape from plugin-admission-verdict.test.sh).
REFUSED='skipping plugin org.evoframework.alarm: admission failed (admission error: org.evoframework.alarm: parse privileges.yaml: YAML parse error at line 17)'
out="$(admit abc123 "$REFUSED" org.evoframework.network org.evoframework.storage.usb)"
if grep -qx 'ADMISSION_FAILURES=1' <<<"$out" && grep -q 'plugin org.evoframework.alarm refused at admission' <<<"$out"; then
    pass "a logged refusal fails that plugin, named, count 1"
else
    fail "refusal: $out"
fi
out="$(admit abc123 "$REFUSED" "${SHIPPED[@]}")"
if grep -qx 'ADMISSION_FAILURES=1' <<<"$out"; then
    pass "a refusal fails the plugin even when a socket exists for it"
else
    fail "refusal with socket: $out"
fi
out="$(admit abc123 '' org.evoframework.network org.evoframework.storage.usb)"
if grep -qx 'ADMISSION_FAILURES=1' <<<"$out" && grep -q 'plugin org.evoframework.alarm not admitted: no /run/evo/plugins/org.evoframework.alarm.sock' <<<"$out"; then
    pass "a plugin with no socket is not admitted, count 1"
else
    fail "no socket: $out"
fi
out="$(admit abc123 '' org.evoframework.network)"
if grep -qx 'ADMISSION_FAILURES=2' <<<"$out"; then
    pass "two plugins missing → count 2"
else
    fail "two missing: $out"
fi
# The old counter's pattern is not the gate.
out="$(admit abc123 'skipping plugin: admission failed' "${SHIPPED[@]}")"
if grep -qx 'ADMISSION_FAILURES=0' <<<"$out"; then
    pass "the old pattern '^skipping plugin: admission failed\$' is not what fails a plugin"
else
    fail "old pattern: $out"
fi
# An invocation the installer cannot identify is a failure, not a zero.
out="$(admit '' '' "${SHIPPED[@]}")"
if grep -q 'admission verdict unavailable' <<<"$out" && ! grep -qx 'ADMISSION_FAILURES=0' <<<"$out"; then
    pass "no InvocationID → the verdict is unavailable and counts as failure, not zero"
else
    fail "no invocation: $out"
fi
mv "$STAGE/dist/scripts/lib/plugin-admission-verdict.sh" "$WORK/verdict.sav"
out="$(admit abc123 '' "${SHIPPED[@]}")"
if grep -q 'admission verdict unavailable' <<<"$out" && ! grep -qx 'ADMISSION_FAILURES=0' <<<"$out"; then
    pass "a bundle without the verdict lib is a failure, not a zero"
else
    fail "no lib: $out"
fi
mv "$WORK/verdict.sav" "$STAGE/dist/scripts/lib/plugin-admission-verdict.sh"

names="$( (STAGE_DIR="$STAGE"; eval "$FN_NAMES"; expected_plugin_names_from_stage) | sort | tr '\n' ' ')"
if [[ "$names" == "org.evoframework.alarm org.evoframework.network org.evoframework.storage.usb " ]]; then
    pass "shipped names are the staged plugins that carry manifest.toml and plugin.bin"
else
    fail "shipped names: $names"
fi

# ---- catalogue source ---------------------------------------------------
TOOL="$WORK/evo-plugin-tool"
write_tool() {
    # write_tool <catalogue_source or ''> <exit code>
    cat > "$TOOL" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$WORK/toolargs"
if [[ "$2" != "0" ]]; then echo "error: connect $WORK/sock: Permission denied (os error 13)" >&2; exit $2; fi
echo "steward capabilities:"
echo "  wire_version:     1"
if [[ -n "$1" ]]; then echo "  catalogue_source: $1"; fi
echo "  clock_trust:      trusted"
EOF
    chmod +x "$TOOL"
}
catalogue() {
    : > "$WORK/toolargs"; rm -f "$WORK/journal-called"
    cat > "$STUBS/journalctl" <<EOF
#!/usr/bin/env bash
: > "$WORK/journal-called"
echo '{"F_SOURCE":"configured","MESSAGE":"catalogue loaded"}'
EOF
    chmod +x "$STUBS/journalctl"
    (
        set +e
        PATH="$STUBS:$PATH"
        EVO_PLUGIN_TOOL_BIN="${TOOL_PATH:-$TOOL}"
        EVO_STEWARD_SOCKET="$WORK/sock"
        EVO_INSTALL_SOCKET_WAIT_SECS=1
        eval "$FN_CAT"
        read_catalogue_source
        echo "CATALOGUE_SOURCE=$CATALOGUE_SOURCE"
    ) 2>&1
    echo "exit=$?"
}

for want in configured lkg builtin; do
    write_tool "$want" 0
    out="$(catalogue)"
    if grep -qx "CATALOGUE_SOURCE=$want" <<<"$out"; then
        pass "describe_capabilities answering '$want' is read as '$want'"
    else
        fail "catalogue $want: $out"
    fi
done
if grep -q -- "admin describe-capabilities --socket $WORK/sock" "$WORK/toolargs"; then
    pass "the steward is asked with admin describe-capabilities on its client socket"
else
    fail "tool args: $(cat "$WORK/toolargs")"
fi

write_tool "" 0
out="$(catalogue)"
if grep -qx 'CATALOGUE_SOURCE=unknown' <<<"$out"; then
    pass "an answer with no catalogue_source field is 'unknown', which fails the gate"
else
    fail "missing field: $out"
fi

# Root cannot read the socket: the install stops and says why, and the
# journal is never consulted.
write_tool "" 13
out="$(catalogue)"
if grep -q 'describe_capabilities on .* failed (rc=13)' <<<"$out" \
    && grep -q 'Permission denied' <<<"$out" \
    && grep -q 'stopping' <<<"$out" \
    && ! grep -q 'CATALOGUE_SOURCE=' <<<"$out" \
    && [[ ! -e "$WORK/journal-called" ]]; then
    pass "an unreadable socket stops the install with the error and does not fall back to the journal"
else
    fail "unreadable socket: $out"
fi
if grep -q 'exit=5' <<<"$out"; then
    pass "the stop is exit 5"
else
    fail "exit status: $out"
fi

TOOL_PATH="$WORK/no-such-tool" out="$(TOOL_PATH="$WORK/no-such-tool" catalogue)"
if grep -q 'evo-plugin-tool is not installed' <<<"$out" && grep -q 'exit=5' <<<"$out" && [[ ! -e "$WORK/journal-called" ]]; then
    pass "a missing evo-plugin-tool stops the install, no journal fallback"
else
    fail "missing tool: $out"
fi

# The shipped function no longer greps the journal for either fact.
if ! grep -vE '^[[:space:]]*#' <<<"$FN_CAT"$'\n'"$FN_ADMIT" | grep -qE 'catalogue loaded|F_SOURCE|admission failed\$'; then
    pass "neither function reads the old journal patterns"
else
    fail "an old journal pattern is still read"
fi
if ! grep -nE "grep -c '\^skipping plugin: admission failed\\$'|catalogue loaded" "$INSTALLER" | grep -vE '^[0-9]+:[[:space:]]*#' | grep -q .; then
    pass "evo-install.sh carries no journal read of admission failures or catalogue source"
else
    fail "evo-install.sh still greps the journal for admission or the catalogue"
fi

# subject_not_declared is reported, not measured.
if grep -qE '^NOT_DECLARED="unmeasured"$' "$INSTALLER" \
    && grep -q 'subject_not_declared = "\${NOT_DECLARED}"' "$INSTALLER"; then
    pass "subject_not_declared is initialised unmeasured and recorded as the string"
else
    fail "subject_not_declared is not reported as unmeasured"
fi

echo "summary: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
