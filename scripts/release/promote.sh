#!/usr/bin/env bash
#
# promote.sh — eng-side → public-side squash-and-scrub release cut.
#
# Builds a staging tree from the named eng-side tag, scrubs paths
# listed in `.scrub-exclude`, regenerates Cargo.lock against the
# filtered workspace, runs the standard preflight gates against
# the staging tree (leak grep + fmt --check + clippy + test), and
# applies the result to the public repo's main branch as a single
# squashed commit on top of `--prev-tag`. Tags + pushes are gated
# by `--no-push` for review-before-publish flows.
#
# Replaces the seven manual decision points the inaugural cut
# went through; the operator runs the script with `--dry-run`
# first, reads the planned diff, then re-runs without
# `--dry-run` to actually mutate the public repo.
#
# Workflow-preservation contract: the wipe-and-copy step in §6
# preserves the PUBLIC repo's `.github/workflows/` directory
# verbatim and strips any workflow files from staging so `cp -a`
# cannot leak eng-side workflow content into the public tree.
# The public workflow set is the canonical shipping surface;
# a wipe that copied staging over the public workflow directory
# would delete public workflows or route public CI to the wrong
# runner pool. This is a HARD invariant of the tool: never
# remove the preservation predicate without operator
# authorisation.
#
# `--dry-run` prints three buckets against the post-scrub
# staging tree before any public mutation:
#   WORKFLOW KEEP — public workflow filenames that survive
#   WOULD ADD     — paths staging would introduce
#   WOULD DELETE  — public paths staging would remove
# Staging `.github/workflows/` and `target/` are excluded from
# ADD/DELETE because the mutate path strips them.
#
# Usage:
#
#   scripts/release/promote.sh \
#     --tag VERSION \
#     --public-repo PATH \
#     [--prev-tag VERSION] \
#     [--dry-run] \
#     [--no-push]
#
# Required arguments:
#
#   --tag VERSION
#     The eng-side tag to promote. Must already exist locally
#     (`git tag` in the eng working tree). The script does not
#     mint or move the eng-side tag; tag minting is a separate
#     authoring step the operator runs before promote.
#
#   --public-repo PATH
#     Filesystem path to a clone of the public evo-device-audio repo.
#     Working tree must be clean and on `main`. The script does
#     not clone the public repo for you; clone first, then point
#     this argument at the clone.
#
# Optional arguments:
#
#   --prev-tag VERSION
#     The previous public-side release tag. The squashed commit
#     is built on top of this tag (via `git reset --soft`). When
#     omitted the script auto-derives the latest matching tag
#     from the public repo (`git describe --abbrev=0 --tags`).
#
#   --dry-run
#     Run every check step but mutate nothing. The staging
#     tempdir is built and verified; the public repo is not
#     touched; no tag is created; no push happens. Used for
#     review-before-publish workflow. The script prints the
#     planned tree diff against the public main as the final
#     output so the operator sees exactly what would land.
#
#   --no-push
#     Mutate the public repo (commit + tag) but skip the final
#     `git push`. Used when the operator wants to inspect the
#     local public-repo state, run additional manual checks,
#     and trigger the push from a separate command.
#
# Preconditions enforced:
#
#   - eng working tree clean (`git status --porcelain` empty).
#   - eng tag exists.
#   - public-repo path is a git repo.
#   - public-repo working tree clean.
#   - public-repo on `main` branch.
#   - prev-tag exists in public repo (if explicit) OR public repo
#     has at least one tag matching the version pattern.
#
# An existing public tag is classified by promote-tag-guard.sh. When
# the public checkout is a linked worktree of the eng repository, the
# tag the eng side minted at HEAD is the same ref; promote moves it
# onto the squash commit. A tag on any other commit, or in a
# separate public repository, is a published tag and is refused
# without --allow-retag.
#
# Refuses to proceed if any precondition fails. Refuses to
# proceed if any preflight gate (leak grep, fmt --check, clippy,
# test) fails on the staging tree.

set -euo pipefail

# -------------------------------------------------------------
# Argument parsing
# -------------------------------------------------------------

TAG=""
PUBLIC_REPO=""
PREV_TAG=""
DRY_RUN=0
NO_PUSH=0
ALLOW_RETAG=0
ALLOW_STALE_ENG_TAG=0
PUBLIC_TAG_EXISTS=0
MOVE_ENG_TAG=0

# Staging cargo gates use the public CI MSRV, not the host default.
TOOLCHAIN="${CARGO_TOOLCHAIN:-1.85}"

# Every commit and tag this script makes carries the release
# identity, whatever the checkout or the machine is set to.
RELEASE_COMMIT_NAME="Just a nerd"
RELEASE_COMMIT_EMAIL="157698061+foonerd@users.noreply.github.com"
export GIT_AUTHOR_NAME="${RELEASE_COMMIT_NAME}"
export GIT_AUTHOR_EMAIL="${RELEASE_COMMIT_EMAIL}"
export GIT_COMMITTER_NAME="${RELEASE_COMMIT_NAME}"
export GIT_COMMITTER_EMAIL="${RELEASE_COMMIT_EMAIL}"

print_usage() {
    sed -n '2,/^# Refuses/p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --tag)
            TAG="$2"
            shift 2
            ;;
        --public-repo)
            PUBLIC_REPO="$2"
            shift 2
            ;;
        --prev-tag)
            PREV_TAG="$2"
            shift 2
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --no-push)
            NO_PUSH=1
            shift
            ;;
        --allow-retag)
            ALLOW_RETAG=1
            shift
            ;;
        --allow-stale-eng-tag)
            ALLOW_STALE_ENG_TAG=1
            shift
            ;;
        -h|--help)
            print_usage
            exit 0
            ;;
        *)
            echo "promote.sh: unknown argument: $1" >&2
            echo "Run with --help for usage." >&2
            exit 2
            ;;
    esac
done

if [[ -z "${TAG}" ]]; then
    echo "promote.sh: --tag is required" >&2
    exit 2
fi
if [[ -z "${PUBLIC_REPO}" ]]; then
    echo "promote.sh: --public-repo is required" >&2
    exit 2
fi

# Tag-format contract: strict semver plus optional 4-segment
# closure-tag form plus optional prerelease suffix. Matches the
# regex enforced by the publish workflow on the public side; we
# refuse here so a malformed tag never reaches `git archive`.
#
#   vMAJOR.MINOR.PATCH                  base release
#   vMAJOR.MINOR.PATCH.CLOSURE          closure tag (point release)
#   vMAJOR.MINOR.PATCH-rc.N             prerelease
#   vMAJOR.MINOR.PATCH.CLOSURE-rc.N     closure-tag prerelease (rare but accepted)
TAG_FORMAT_REGEX='^v[0-9]+\.[0-9]+\.[0-9]+(\.[0-9]+)?(-[0-9A-Za-z.-]+)?$'
if ! [[ "${TAG}" =~ ${TAG_FORMAT_REGEX} ]]; then
    cat >&2 <<EOF
promote.sh: --tag does not match the release format contract.

Got:    ${TAG}
Regex:  ${TAG_FORMAT_REGEX}

Accepted shapes:
  v<MAJOR>.<MINOR>.<PATCH>                          e.g. v1.2.3
  v<MAJOR>.<MINOR>.<PATCH>.<CLOSURE>                e.g. v1.2.3.1
  v<MAJOR>.<MINOR>.<PATCH>-<PRERELEASE>             e.g. v1.2.4-rc.1
  v<MAJOR>.<MINOR>.<PATCH>.<CLOSURE>-<PRERELEASE>   e.g. v1.2.3.1-rc.2

The publish workflow on the public side enforces the same regex;
malformed tags would burn a CI cycle there. Fail fast here instead.
EOF
    exit 2
fi
if [[ -n "${PREV_TAG}" ]] && ! [[ "${PREV_TAG}" =~ ${TAG_FORMAT_REGEX} ]]; then
    echo "promote.sh: --prev-tag does not match the release format contract: ${PREV_TAG}" >&2
    echo "Same regex applies: ${TAG_FORMAT_REGEX}" >&2
    exit 2
fi

# Resolve to absolute paths so subsequent cd's stay coherent.
if [[ ! -d "${PUBLIC_REPO}" ]]; then
    echo "promote.sh: --public-repo path does not exist: ${PUBLIC_REPO}" >&2
    exit 2
fi
PUBLIC_REPO="$(cd "${PUBLIC_REPO}" && pwd)"

ENG_REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# shellcheck source=scripts/release/promote-tag-guard.sh
source "$(dirname "${BASH_SOURCE[0]}")/promote-tag-guard.sh"

# -------------------------------------------------------------
# Logging helpers
# -------------------------------------------------------------

log_step() {
    printf '\n[promote.sh] %s\n' "$*" >&2
}

log_dry() {
    printf '[promote.sh][dry-run] %s\n' "$*" >&2
}

log_warn() {
    printf '[promote.sh][WARN] %s\n' "$*" >&2
}

log_error() {
    printf '[promote.sh][ERROR] %s\n' "$*" >&2
}

write_promote_report() {
    local status="$1"
    local report_dir="${ENG_REPO_ROOT}/dist/release/promote-reports"
    mkdir -p "${report_dir}"
    local stamp
    stamp="$(date -u +%Y%m%dT%H%M%SZ)"
    local report="${report_dir}/${TAG}-${stamp}.txt"
    {
        echo "tag=${TAG}"
        echo "status=${status}"
        echo "utc=${stamp}"
        echo "eng_root=${ENG_REPO_ROOT}"
        echo "eng_head=$(git -C "${ENG_REPO_ROOT}" rev-parse HEAD 2>/dev/null || true)"
        echo "eng_tag=$(git -C "${ENG_REPO_ROOT}" rev-parse "refs/tags/${TAG}^{}" 2>/dev/null || true)"
        echo "public_repo=${PUBLIC_REPO}"
        echo "prev_tag=${PREV_TAG}"
        echo "dry_run=${DRY_RUN}"
        echo "no_push=${NO_PUSH}"
        echo "allow_retag=${ALLOW_RETAG}"
        echo "allow_stale_eng_tag=${ALLOW_STALE_ENG_TAG}"
        echo "public_tag_exists=${PUBLIC_TAG_EXISTS}"
        echo "move_eng_tag=${MOVE_ENG_TAG}"
        echo "public_head=$(git -C "${PUBLIC_REPO}" rev-parse HEAD 2>/dev/null || true)"
    } >"${report}"
    log_step "Promote report: ${report}"
}


# File-level promote plan. Workflows are a keep-list, not an
# add/delete, because the mutate path restores public workflows
# after wipe. Staging target/ is stripped before copy.
print_promote_plan() {
    local public_repo="$1"
    local staging="$2"
    local pub_file stg_file

    printf 'WORKFLOW KEEP\n'
    if [[ -d "${public_repo}/.github/workflows" ]]; then
        ls -1 "${public_repo}/.github/workflows"
    else
        printf '(none)\n'
    fi

    pub_file="$(mktemp)"
    stg_file="$(mktemp)"
    git -C "${public_repo}" ls-files >"${pub_file}.raw"
    grep -v '^\.github/workflows/' "${pub_file}.raw" >"${pub_file}.keep" || true
    sort "${pub_file}.keep" >"${pub_file}"
    rm -f "${pub_file}.raw" "${pub_file}.keep"
    (
        cd "${staging}"
        find . -mindepth 1 \
            \( -path './.git' -o -path './.git/*' \
               -o -path './.github/workflows' -o -path './.github/workflows/*' \
               -o -path './target' -o -path './target/*' \) -prune \
            -o \( -type f -o -type l \) -print
    ) | sed 's|^\./||' | sort >"${stg_file}"

    printf 'WOULD ADD\n'
    comm -13 "${pub_file}" "${stg_file}"
    printf 'WOULD DELETE\n'
    comm -23 "${pub_file}" "${stg_file}"
    rm -f "${pub_file}" "${stg_file}"
}

# -------------------------------------------------------------
# Precondition checks
# -------------------------------------------------------------

log_step "Verifying preconditions"

if [[ ! -d "${ENG_REPO_ROOT}/.git" ]]; then
    log_error "eng repo root has no .git: ${ENG_REPO_ROOT}"
    exit 3
fi

cd "${ENG_REPO_ROOT}"
if [[ -n "$(git status --porcelain)" ]]; then
    log_error "eng working tree is dirty; commit or stash first"
    git status --short >&2
    exit 3
fi

if ! git rev-parse --verify --quiet "refs/tags/${TAG}" >/dev/null; then
    log_error "eng tag does not exist: ${TAG}"
    log_error "Tags available:"
    git tag --list | tail -10 >&2 || true
    exit 3
fi

# Accept a normal repo (.git dir) or a linked worktree (.git file).
if [[ ! -e "${PUBLIC_REPO}/.git" ]] || ! git -C "${PUBLIC_REPO}" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    log_error "public-repo path is not a git repo: ${PUBLIC_REPO}"
    exit 3
fi

cd "${PUBLIC_REPO}"
if [[ -n "$(git status --porcelain)" ]]; then
    log_error "public-repo working tree is dirty: ${PUBLIC_REPO}"
    git status --short >&2
    exit 3
fi

PUBLIC_BRANCH="$(git rev-parse --abbrev-ref HEAD)"
if [[ "${PUBLIC_BRANCH}" != "main" ]]; then
    log_error "public-repo not on main; on ${PUBLIC_BRANCH}"
    exit 3
fi

if [[ -z "${PREV_TAG}" ]]; then
    PREV_TAG="$(git describe --abbrev=0 --tags 2>/dev/null || true)"
    if [[ -z "${PREV_TAG}" ]]; then
        log_error "public-repo has no tags and --prev-tag was not given"
        exit 3
    fi
    log_step "Auto-derived --prev-tag: ${PREV_TAG}"
fi

if ! git rev-parse --verify --quiet "refs/tags/${PREV_TAG}" >/dev/null; then
    log_error "prev-tag does not exist in public repo: ${PREV_TAG}"
    exit 3
fi

cd "${ENG_REPO_ROOT}"

# The leak step reads the private identifier list. Refuse now, not
# after the staging build, when it cannot be read.
if [[ -z "${EVO_PRIVATE_IDENTIFIER_LIST:-}" || ! -r "${EVO_PRIVATE_IDENTIFIER_LIST}" ]]; then
    log_error "EVO_PRIVATE_IDENTIFIER_LIST must name the private identifier list; the leak step cannot run without it"
    exit 3
fi

log_step "Preconditions OK"
log_step "  eng tag:        ${TAG}"
log_step "  public repo:    ${PUBLIC_REPO}"
log_step "  prev tag:       ${PREV_TAG}"
log_step "  dry-run:        $([[ ${DRY_RUN} -eq 1 ]] && echo yes || echo no)"
log_step "  no-push:        $([[ ${NO_PUSH} -eq 1 ]] && echo yes || echo no)"

# -------------------------------------------------------------
# Stage tempdir + cleanup trap

# -------------------------------------------------------------
# Cut-stability guards — close past remint loops
# -------------------------------------------------------------

cd "${ENG_REPO_ROOT}"
ENG_HEAD="$(git rev-parse HEAD)"
ENG_TAG_COMMIT="$(git rev-parse "refs/tags/${TAG}^{}")"
if [[ "${ENG_HEAD}" != "${ENG_TAG_COMMIT}" ]]; then
    if [[ ${ALLOW_STALE_ENG_TAG} -eq 0 ]]; then
        log_error "eng tag ${TAG} does not point at HEAD"
        log_error "  HEAD: ${ENG_HEAD}"
        log_error "  tag:  ${ENG_TAG_COMMIT}"
        log_error "Remint the eng tag at tip, or pass --allow-stale-eng-tag (rarely)."
        exit 3
    fi
    log_warn "eng tag ${TAG} is stale vs HEAD; --allow-stale-eng-tag set; continuing"
fi

cd "${PUBLIC_REPO}"
case "$(promote_public_tag_state "${ENG_REPO_ROOT}" "${PUBLIC_REPO}" "${TAG}")" in
    absent)
        PUBLIC_TAG_EXISTS=0
        ;;
    eng-tag)
        # The public checkout shares the eng repository's refs, so
        # the tag the eng side minted at HEAD is the only ref there
        # is. It has not been published; promote moves it onto the
        # squash commit.
        log_step "tag ${TAG} is the eng tag at HEAD in a shared repository; it moves onto the squash commit"
        PUBLIC_TAG_EXISTS=1
        MOVE_ENG_TAG=1
        ;;
    *)
        if [[ ${ALLOW_RETAG} -eq 0 ]]; then
            log_error "public tag ${TAG} already exists at $(git rev-parse --short "refs/tags/${TAG}^{}")"
            log_error "Reminting requires --allow-retag (moves the tag with git tag -f)."
            log_error "Without it, git tag dies AFTER the staging workout — the past retry loop."
            exit 3
        fi
        log_warn "public tag ${TAG} exists; --allow-retag set; will git tag -f"
        PUBLIC_TAG_EXISTS=1
        ;;
esac

# Auto-derived prev-tag that sorts AFTER the target tag is the
# premature-shell trap: auto prev-tag newer than the target.
if [[ -n "${PREV_TAG}" && "${PREV_TAG}" != "${TAG}" ]]; then
    newer="$(printf '%s\n%s\n' "${TAG}" "${PREV_TAG}" | sort -V | tail -1)"
    if [[ "${newer}" == "${PREV_TAG}" ]]; then
        log_error "prev-tag ${PREV_TAG} sorts after target ${TAG}"
        log_error "Refuse. Pass an explicit older --prev-tag (last honest closed cut)."
        exit 3
    fi
fi

cd "${ENG_REPO_ROOT}"

# -------------------------------------------------------------

STAGE_DIR="$(mktemp -d -t evo-promote-XXXXXX)"
cleanup() {
    if [[ -n "${STAGE_DIR}" && -d "${STAGE_DIR}" ]]; then
        rm -rf "${STAGE_DIR}"
    fi
}
trap cleanup EXIT

log_step "Staging tempdir: ${STAGE_DIR}"

# -------------------------------------------------------------
# 1. Build staging tree via git archive
# -------------------------------------------------------------

log_step "Step 1/8: Extracting ${TAG} into staging via git archive"

# Prefer refs/tags/ when branch and tag share the cut name.
git archive --format=tar "refs/tags/${TAG}" | tar -xf - -C "${STAGE_DIR}"

if [[ ! -f "${STAGE_DIR}/Cargo.toml" ]]; then
    log_error "staging tree missing Cargo.toml — archive extraction failed"
    exit 4
fi

# -------------------------------------------------------------
# 2. Scrub paths from .scrub-exclude
# -------------------------------------------------------------

log_step "Step 2/8: Applying .scrub-exclude"

SCRUB_EXCLUDE="${STAGE_DIR}/.scrub-exclude"
if [[ ! -f "${SCRUB_EXCLUDE}" ]]; then
    log_error "no .scrub-exclude in tag tree; refuse"
    exit 4
fi
while IFS= read -r path || [[ -n "${path}" ]]; do
    # Skip blank lines and comments.
    path="${path%%#*}"
    path="${path%"${path##*[![:space:]]}"}"  # rtrim
    path="${path#"${path%%[![:space:]]*}"}"  # ltrim
    if [[ -z "${path}" ]]; then continue; fi
    full="${STAGE_DIR}/${path}"
    if [[ -e "${full}" ]]; then
        log_step "  scrubbing: ${path}"
        rm -rf "${full}"
    else
        log_step "  scrub no-op (already absent): ${path}"
    fi
done < "${SCRUB_EXCLUDE}"

# -------------------------------------------------------------
# 3. Workspace member filter + Cargo.lock refresh
# -------------------------------------------------------------

log_step "Step 3/8: Filtering workspace members and refreshing Cargo.lock"

WORKSPACE_TOML="${STAGE_DIR}/Cargo.toml"
if [[ ! -f "${WORKSPACE_TOML}" ]]; then
    log_error "staging tree missing root Cargo.toml after scrub"
    exit 4
fi

# Drop any workspace member entry pointing at a scrubbed crate.
# Conservative: read the workspace.members array, keep only
# entries whose target directory still exists. Rewrite the array
# in-place. This intentionally targets the simple-form
# `members = ["crates/foo", "crates/bar"]` array; multi-line
# arrays are handled by the same Python literal scan below.
python3 - "${WORKSPACE_TOML}" "${STAGE_DIR}" <<'PYEOF'
import re
import sys
from pathlib import Path

toml_path = Path(sys.argv[1])
stage_dir = Path(sys.argv[2])
text = toml_path.read_text()

# Match the `members = [ ... ]` array under [workspace]. Allow
# multi-line content. Conservative: only the first occurrence; a
# valid Cargo.toml has exactly one [workspace].members.
pattern = re.compile(
    r'(?P<prefix>members\s*=\s*\[)(?P<body>[^\]]*)(?P<suffix>\])',
    re.MULTILINE,
)


def filter_body(body: str) -> str:
    out_lines = []
    for line in body.splitlines():
        stripped = line.strip()
        if not stripped:
            out_lines.append(line)
            continue
        # Strip trailing comma + comments to extract the path.
        m = re.match(
            r'^\s*"(?P<path>[^"]+)"\s*,?\s*(#.*)?$',
            line,
        )
        if not m:
            # Preserve unknown shapes verbatim.
            out_lines.append(line)
            continue
        candidate = stage_dir / m.group("path")
        if candidate.is_dir():
            out_lines.append(line)
        else:
            print(
                f"  workspace-member filter: dropping {m.group('path')} "
                f"(scrubbed)",
                file=sys.stderr,
            )
    return "\n".join(out_lines)


m = pattern.search(text)
if not m:
    print("  no [workspace].members array found; skipping filter", file=sys.stderr)
    sys.exit(0)

new_body = filter_body(m.group("body"))
new_text = text[: m.start("body")] + new_body + text[m.end("body") :]
toml_path.write_text(new_text)
print("  workspace-member filter: applied", file=sys.stderr)
PYEOF

# The eng tree can carry a sibling path patch for framework crates
# that are not in a published tag yet. The staging directory has no
# sibling checkout, so that patch cannot resolve. Core is promoted
# before audio, and this cut's tag is that published framework tag.
# Drop the patch table when it is present, and point the framework
# git dependencies at this cut.
python3 - "${WORKSPACE_TOML}" "${TAG}" <<'PY'
import re
import sys
from pathlib import Path

toml_path = Path(sys.argv[1])
tag = sys.argv[2]
text = toml_path.read_text()
dropped, n_drop = re.subn(
    r'\n# Unreleased framework work\.[\s\S]*?'
    r'\n\[patch\."https://github.com/foonerd/evo-core\.git"\][\s\S]*?(?=\n# )',
    "\n",
    text,
    count=1,
)
if n_drop == 0:
    print("  framework pin: no sibling patch table", file=sys.stderr)
    dropped = text
pinned, n_pin = re.subn(
    r'(git = "https://github.com/foonerd/evo-core\.git", tag = ")[^"]+(")',
    lambda m: m.group(1) + tag + m.group(2),
    dropped,
)
if n_pin < 1:
    print("promote.sh: no framework git tags to point at this cut", file=sys.stderr)
    sys.exit(1)
toml_path.write_text(pinned)
print(
    f"  framework pin: patch tables dropped={n_drop}, git tags set to {tag}: {n_pin}",
    file=sys.stderr,
)
PY

# Keep the tag's Cargo.lock and let cargo metadata prune it to the
# filtered workspace. Never delete it and resolve afresh: a fresh
# resolution can pull a dependency the MSRV cannot build.
(
    cd "${STAGE_DIR}"
    cargo "+${TOOLCHAIN}" metadata --format-version 1 > /dev/null
)

# -------------------------------------------------------------
# 4. Leak grep on staging tree
# -------------------------------------------------------------

log_step "Step 4/8: Running leak-grep on staging tree"

# The staging tree is extracted with git archive and is not a git
# checkout, so the gate reads it from the file system (--tree). The
# gate and its positive control are the eng checkout's own: the
# staging tree is the subject of the scan, not the source of the
# scanner. The control runs first; a gate that has not just been
# shown to fire, in the mode used here, proves nothing by passing.
# Both read the private identifier list and fail without it; neither
# is given --public-classes-only here.
LEAK_GATE="${ENG_REPO_ROOT}/scripts/preflight/check-public-leaks.sh"
LEAK_CONTROL="${ENG_REPO_ROOT}/scripts/preflight/check-public-leaks-positive.sh"
if [[ ! -x "${LEAK_GATE}" || ! -x "${LEAK_CONTROL}" ]]; then
    log_error "leak gate or its positive control missing under ${ENG_REPO_ROOT}/scripts/preflight"
    exit 4
fi
log_step "Step 4a/8: Leak positive-control (checkout and plain tree)"
bash "${LEAK_CONTROL}"
log_step "Step 4b/8: Leak gate over every file of the staging tree"
bash "${LEAK_GATE}" --tree "${STAGE_DIR}"

# -------------------------------------------------------------
# 5. fmt + clippy + test on staging tree
# -------------------------------------------------------------

log_step "Step 5/8: Running cargo +${TOOLCHAIN} fmt --check on staging tree"
(
    cd "${STAGE_DIR}"
    cargo "+${TOOLCHAIN}" fmt --all -- --check
)

log_step "Step 6/8: Running cargo +${TOOLCHAIN} clippy on staging tree"
(
    cd "${STAGE_DIR}"
    cargo "+${TOOLCHAIN}" clippy --workspace --all-targets --locked -- -D warnings
)

log_step "Step 7/8: Running cargo +${TOOLCHAIN} test --workspace --lib on staging tree"
(
    cd "${STAGE_DIR}"
    cargo "+${TOOLCHAIN}" test --workspace --lib --locked
)

# -------------------------------------------------------------
# 6. Apply staging to public main
# -------------------------------------------------------------

if [[ ${DRY_RUN} -eq 1 ]]; then
    log_step "Step 8/8: --dry-run set; not mutating public repo"
    print_promote_plan "${PUBLIC_REPO}" "${STAGE_DIR}"
    log_dry "would: cd ${PUBLIC_REPO}"
    log_dry "would: git reset --soft ${PREV_TAG}"
    log_dry "would: preserve public .github/workflows/ verbatim across the wipe"
    log_dry "would: replace working tree with staging contents (workflows stripped from staging)"
    log_dry "would: git add -A && git commit -m 'release ${TAG}'"
    if [[ ${ALLOW_RETAG} -eq 1 ]]; then
        log_dry "would: git tag -f ${TAG}  (--allow-retag)"
    elif [[ ${MOVE_ENG_TAG} -eq 1 ]]; then
        log_dry "would: git tag -f ${TAG}  (eng tag at HEAD in a shared repository)"
    else
        log_dry "would: git tag ${TAG}"
    fi
    if [[ ${NO_PUSH} -eq 0 ]]; then
        log_dry "would: git push --force-with-lease origin main"
        log_dry "would: git push --force origin ${TAG}"
    fi
    log_step "Dry-run complete; staging tree validated against public-leak / fmt / clippy / test"
    write_promote_report dry-run-ok
    exit 0
fi

log_step "Step 8/8: Applying staging to public main"
(
    cd "${PUBLIC_REPO}"

    git reset --soft "refs/tags/${PREV_TAG}"

    # Preserve public .github/workflows/ across the wipe. The
    # public workflow set is the canonical shipping surface;
    # a wipe-and-copy that let staging land workflows over the
    # public tree would delete public workflows or route public
    # CI to the wrong runner pool. This is a HARD invariant of
    # the tool: never remove the preservation predicate without
    # operator authorisation.
    PRESERVED_WORKFLOWS="$(mktemp -d -t evo-promote-workflows-XXXXXX)"
    if [[ -d ".github/workflows" ]]; then
        cp -a ".github/workflows/." "${PRESERVED_WORKFLOWS}/"
    fi

    # Wipe the working tree (except .git) and replace from
    # staging. The reset --soft preserves the index pointing at
    # prev-tag; the per-file replace below builds the new
    # squashed commit's content.
    find . -mindepth 1 -maxdepth 1 ! -name ".git" -exec rm -rf {} +

    # Strip staging's target/ before copy. Steps 4-7 (fmt / clippy /
    # test) run cargo IN STAGING and leave a target/ tree behind;
    # copying that over creates race hazards on cp -a against any
    # parallel cargo state on public and bloats the release commit
    # with build artefacts that are never part of the shipped
    # source. The .scrub-exclude iteration at Step 2 runs BEFORE
    # cargo populates target, so the entry there is a no-op — target/
    # has to be stripped here, at the last moment before cp reads
    # staging.
    rm -rf "${STAGE_DIR}/target"

    # Strip any workflows staging tried to introduce so cp -a
    # cannot leak eng-side workflow content into the public tree.
    rm -rf "${STAGE_DIR}/.github/workflows"

    # cp -a preserves attributes + dotfiles. The trailing /. on
    # the source ensures hidden files are copied too.
    cp -a "${STAGE_DIR}/." .

    # Restore preserved public workflows verbatim.
    if [[ -n "$(ls -A "${PRESERVED_WORKFLOWS}" 2>/dev/null || true)" ]]; then
        mkdir -p ".github/workflows"
        cp -a "${PRESERVED_WORKFLOWS}/." ".github/workflows/"
    fi
    rm -rf "${PRESERVED_WORKFLOWS}"

    git add -A
    git commit -m "release ${TAG}"
    promote_apply_tag "${TAG}" "${ALLOW_RETAG}" "${MOVE_ENG_TAG}"
)

# What is about to be published besides the tree: the commits this
# run adds to the public branch, and the tag. Read before the
# no-push exit too, because a reviewed checkout is pushed by hand.
OUTGOING_BASE="refs/tags/${PREV_TAG}"
if git -C "${PUBLIC_REPO}" rev-parse --verify --quiet refs/remotes/origin/main >/dev/null; then
    OUTGOING_BASE="refs/remotes/origin/main"
fi
if ! bash "${ENG_REPO_ROOT}/scripts/release/check-release-commits.sh" \
    --repo "${PUBLIC_REPO}" --range "${OUTGOING_BASE}..HEAD" --tag "${TAG}" \
    --name "${RELEASE_COMMIT_NAME}" --email "${RELEASE_COMMIT_EMAIL}"; then
    log_error "the commit or the tag about to be published did not pass; nothing was pushed"
    exit 4
fi

log_step "Public main updated; tag ${TAG} created locally"

# -------------------------------------------------------------
# 7. Push
# -------------------------------------------------------------

if [[ ${NO_PUSH} -eq 1 ]]; then
    write_promote_report no-push-local
    log_step "--no-push set; review the public repo state and push manually"
    log_step "  cd ${PUBLIC_REPO}"
    log_step "  git push --force-with-lease origin main"
    log_step "  git push --force origin ${TAG}"
    exit 0
fi

log_step "Pushing public main + tag ${TAG}"
(
    cd "${PUBLIC_REPO}"
    git push --force-with-lease origin main
    git push --force "origin" "refs/tags/${TAG}"
)

# Tag alone is not a cut. Every promote publishes a GitHub Release.
ensure_github_release() {
    local repo_dir="$1" tag="$2"
    command -v gh >/dev/null 2>&1 || {
        log_error "gh CLI required to create GitHub Release ${tag} (tag alone is refused)"
        exit 1
    }
    local slug
    slug="$(git -C "${repo_dir}" remote get-url origin \
        | sed -E 's#.*[:/]([^/]+/[^/.]+)(\.git)?$#\1#')"
    if gh release view "${tag}" --repo "${slug}" >/dev/null 2>&1; then
        log_step "GitHub Release ${tag} already on ${slug}"
    else
        gh release create "${tag}" \
            --repo "${slug}" \
            --title "${tag}" \
            --notes "Public cut ${tag}." \
            --latest=false
        log_step "Created GitHub Release ${tag} on ${slug}"
    fi
}
ensure_github_release "${PUBLIC_REPO}" "${TAG}"

write_promote_report promote-ok
log_step "Promote complete: ${TAG} published to ${PUBLIC_REPO} (tag + GitHub Release)"
