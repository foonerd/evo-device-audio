#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
#
# promote-tag-guard.sh — what an existing public tag means to promote.sh.
#
# Sourced by scripts/release/promote.sh. Defines one function and
# runs nothing.
#
#   promote_public_tag_state ENG_REPO PUBLIC_REPO TAG
#
# prints exactly one word:
#
#   absent      the public checkout has no refs/tags/TAG. Promote
#               creates the tag.
#
#   eng-tag     the public checkout shares the eng repository's refs
#               (a linked worktree), refs/tags/TAG points at eng HEAD,
#               and the public HEAD is a different commit. The tag is
#               the one the eng side minted for this cut and has not
#               been published. Promote moves that one ref onto the
#               squash commit with `git tag -f`.
#
#   published   any other existing tag: a separate public repository,
#               a tag on any commit other than eng HEAD, or a tag that
#               already sits on the public HEAD. Promote refuses
#               without --allow-retag.
#
# A repository or ref that cannot be read is reported as published,
# so the refusing answer is the default.
#
#   promote_apply_tag TAG ALLOW_RETAG MOVE_ENG_TAG
#
# runs in the public checkout after the squash commit. It moves the
# tag with `git tag -f` when ALLOW_RETAG or MOVE_ENG_TAG is 1, and
# creates it with plain `git tag` otherwise (git refuses when the
# tag exists).

promote_public_tag_state() {
    local eng="$1" pub="$2" tag="$3"
    local tag_commit eng_head pub_head eng_common pub_common

    git -C "${pub}" rev-parse --git-dir >/dev/null 2>&1 || { echo published; return 0; }

    tag_commit="$(git -C "${pub}" rev-parse --verify --quiet "refs/tags/${tag}^{commit}" 2>/dev/null)" || {
        if git -C "${pub}" rev-parse --verify --quiet "refs/tags/${tag}" >/dev/null 2>&1; then
            echo published
        else
            echo absent
        fi
        return 0
    }

    eng_head="$(git -C "${eng}" rev-parse HEAD 2>/dev/null)" || { echo published; return 0; }
    pub_head="$(git -C "${pub}" rev-parse HEAD 2>/dev/null)" || { echo published; return 0; }
    eng_common="$(cd "${eng}" && cd "$(git rev-parse --git-common-dir 2>/dev/null)" 2>/dev/null && pwd -P)" || eng_common=""
    pub_common="$(cd "${pub}" && cd "$(git rev-parse --git-common-dir 2>/dev/null)" 2>/dev/null && pwd -P)" || pub_common=""

    if [[ -n "${eng_common}" && "${eng_common}" == "${pub_common}" \
        && "${tag_commit}" == "${eng_head}" \
        && "${pub_head}" != "${eng_head}" ]]; then
        echo eng-tag
    else
        echo published
    fi
}

promote_apply_tag() {
    local tag="$1" allow_retag="$2" move_eng_tag="$3"
    if [[ "${allow_retag}" -eq 1 || "${move_eng_tag}" -eq 1 ]]; then
        git tag -f "${tag}"
    else
        git tag "${tag}"
    fi
}
