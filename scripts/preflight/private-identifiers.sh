#!/usr/bin/env bash
#
# private-identifiers.sh — read the private identifier list.
#
# Sourced by the leak gates; defines load_private_identifiers.
#
# Some strings must never be published and cannot be described by a
# general pattern: the addresses, host names, accounts and network
# names of the infrastructure a release is validated on, and the
# maintainers' own contact details. A gate that spells them out
# publishes them, so none of them is written in this repository.
# They are kept in one file outside every repository, and the
# environment variable EVO_PRIVATE_IDENTIFIER_LIST holds its path.
#
# File format. One class per line, TAB-separated:
#
#   label <TAB> expression <TAB> sample [<TAB> only=NAME[,NAME...]]
#
#   label       what the class is; printed above its hits
#   expression  POSIX extended regular expression
#   sample      a string the expression matches; the positive
#               controls plant it to prove the class can fire
#   only=       the class applies in the named repositories only
#
# Blank lines and lines starting with '#' are ignored.
#
# load_private_identifiers REPO_NAME
#
#   Fills PRIVATE_LABELS, PRIVATE_PATTERNS and PRIVATE_SAMPLES with
#   the classes that apply to REPO_NAME, in file order. Returns 1,
#   with the reason on stderr, when the variable is unset, the file
#   cannot be read, a line is malformed, an expression is invalid
#   or matches an empty line, a sample is not matched by its own
#   expression, or no class applies. The reason names a line number
#   and never quotes the file.

load_private_identifiers() {
    local repo="${1:-}" list="${EVO_PRIVATE_IDENTIFIER_LIST:-}"
    local line label pattern sample only extra n=0 rc
    PRIVATE_LABELS=()
    PRIVATE_PATTERNS=()
    PRIVATE_SAMPLES=()

    if [[ -z "${repo}" ]]; then
        echo "private identifier list: the caller named no repository." >&2
        return 1
    fi
    if [[ -z "${list}" ]]; then
        echo "private identifier list: EVO_PRIVATE_IDENTIFIER_LIST is not set." >&2
        return 1
    fi
    if [[ ! -f "${list}" || ! -r "${list}" ]]; then
        echo "private identifier list: the file named in EVO_PRIVATE_IDENTIFIER_LIST cannot be read." >&2
        return 1
    fi

    while IFS= read -r line || [[ -n "${line}" ]]; do
        n=$((n + 1))
        if [[ -z "${line//[[:space:]]/}" || "${line}" == \#* ]]; then
            continue
        fi
        label="" pattern="" sample="" only="" extra=""
        IFS=$'\t' read -r label pattern sample only extra <<<"${line}"
        if [[ -z "${label}" || -z "${pattern}" || -z "${sample}" || -n "${extra}" ]]; then
            echo "private identifier list: line ${n} is not label, expression, sample." >&2
            return 1
        fi
        if [[ -n "${only}" && "${only}" != only=?* ]]; then
            echo "private identifier list: line ${n} has a fourth field that is not only=NAME." >&2
            return 1
        fi

        rc=0
        printf '%s\n' "${sample}" | grep -qE -- "${pattern}" 2>/dev/null || rc=$?
        if [[ ${rc} -eq 1 ]]; then
            echo "private identifier list: line ${n}: the sample is not matched by its own expression." >&2
            return 1
        elif [[ ${rc} -ne 0 ]]; then
            echo "private identifier list: line ${n}: the expression is not valid." >&2
            return 1
        fi
        if printf '\n' | grep -qE -- "${pattern}" 2>/dev/null; then
            echo "private identifier list: line ${n}: the expression matches an empty line." >&2
            return 1
        fi

        if [[ -n "${only}" && ",${only#only=}," != *",${repo},"* ]]; then
            continue
        fi
        PRIVATE_LABELS+=("${label}")
        PRIVATE_PATTERNS+=("${pattern}")
        PRIVATE_SAMPLES+=("${sample}")
    done <"${list}"

    if [[ ${#PRIVATE_PATTERNS[@]} -eq 0 ]]; then
        echo "private identifier list: no class applies to ${repo}." >&2
        return 1
    fi
    return 0
}
