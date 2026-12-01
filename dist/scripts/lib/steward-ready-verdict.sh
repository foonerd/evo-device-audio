# shellcheck shell=bash
#
# Pure decision: is the steward this deploy just started ready, as a
# healthy steward at its default log level shows it. Reads only its
# arguments, so the regression tests under dist/scripts/tests/ can
# drive it with a journal and a socket listing instead of a box.
#
# The steward logs "evo ready", "fast path listening" and the
# listener lines at info (LOGGING.md section 2), and a steward at its
# default warn level writes none of them. So the journal cannot be
# the only witness: the steward's own client socket, evo.sock, is
# bound and listening exactly when those lines would have been
# written, and that is read from the kernel's table of listening
# unix sockets. Either witness is enough. A steward that is active
# but shows neither is the only case that warns.

# The lines an info-level steward writes when it is ready.
STEWARD_READY_PATTERN='evo [a-z0-9-]+ listener ready|runtime: ready|OOP (plugin|warden\+respondent) server bound|evo ready|server listening|fast path listening'

# steward_listening_sockets <ss -lxn output>
#   Prints the steward's own listening socket paths, one per line.
#   The out-of-process plugin sockets under plugins/ are not the
#   steward's and are never counted.
steward_listening_sockets() {
    local listening="$1"
    { grep -E '(^|[[:space:]])LISTEN([[:space:]]|$)' <<<"${listening}" || true; } \
        | { grep -oE '[^[:space:]]*/evo\.sock' || true; } \
        | { grep -v '/plugins/' || true; } \
        | sort -u
}

# steward_ready_verdict <journal> <listening>
#   journal    `journalctl -u evo -o cat` since the steward started
#   listening  `ss -lxn` on the target
#   Prints one line; returns non-zero only when neither witness is
#   present.
steward_ready_verdict() {
    local journal="$1" listening="$2" socks hits
    socks="$(steward_listening_sockets "${listening}")"
    hits="$(grep -cE "${STEWARD_READY_PATTERN}" <<<"${journal}" || true)"
    if [[ -n "${socks}" ]]; then
        echo "  [ok]  steward listening on $(tr '\n' ' ' <<<"${socks}" | sed 's/ $//')"
        return 0
    fi
    if [[ "${hits}" -ge 1 ]]; then
        echo "  [ok]  steward emitted ready / listening signals (${hits} matching lines)"
        return 0
    fi
    echo "  [WARN] evo.service is active but its client socket (evo.sock) is not listening and the journal shows no ready signal"
    echo "         (check 'journalctl -u evo --no-pager -n 80' on the target)"
    return 1
}
