#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Just a Nerd
"""Print the bundle-manifest table that names one plugin bundle.

Usage:
    plugin-bundle-record.py PLUGIN TARBALL

A distribution bundle is composed from signed plugin bundles. For the
plugin bundle TARBALL of PLUGIN this prints, as TOML:

    [plugin_bundles."<plugin>"]
    version = "<the bundle's own [plugin].version>"
    sha256 = "<SHA-256 of TARBALL, the hash a registry lists for it>"
    plugin_bin_sha256 = "<SHA-256 of the bundle's plugin.bin>"

The installer hands the bundle manifest to the updater's worker, which
records each named plugin that is on the box unchanged, so a check does
not offer a freshly installed box its own install.

A tarball without exactly one top-level manifest.toml, without a
plugin.bin beside it, or whose own name differs from PLUGIN, is an
error. A version the updater does not compare (anything but dotted
digits) prints nothing: the updater never offers such a plugin, so there
is nothing to record.
"""

from __future__ import annotations

import hashlib
import json
import re
import sys
import tarfile
import tomllib
from pathlib import Path

# The updater worker's rule: N(.N){0,4}, each part at most six digits.
DOTTED = re.compile(r"\d{1,6}(\.\d{1,6}){0,4}", re.ASCII)


def fail(message: str) -> None:
    sys.stderr.write(f"plugin-bundle-record: {message}\n")
    sys.exit(1)


def main() -> None:
    if len(sys.argv) != 3:
        fail("usage: plugin-bundle-record.py PLUGIN TARBALL")
    plugin, path = sys.argv[1], Path(sys.argv[2])
    if not path.is_file():
        fail(f"{path} is not a file")
    with tarfile.open(path, "r:gz") as tar:
        manifests = [
            m for m in tar.getmembers()
            if m.isfile() and m.name.count("/") == 1 and m.name.endswith("/manifest.toml")
        ]
        if len(manifests) != 1:
            fail(f"{path}: expected one top-level manifest.toml, found {len(manifests)}")
        top = manifests[0].name.split("/", 1)[0]
        manifest = tomllib.loads(tar.extractfile(manifests[0]).read().decode("utf-8"))
        try:
            member = tar.getmember(f"{top}/plugin.bin")
        except KeyError:
            fail(f"{path}: no plugin.bin beside manifest.toml")
        if not member.isfile():
            fail(f"{path}: plugin.bin is not a regular file")
        plugin_bin = hashlib.sha256(tar.extractfile(member).read()).hexdigest()
    section = manifest.get("plugin", {})
    if section.get("name") != plugin:
        fail(f"{path}: bundle names {section.get('name')!r}, not {plugin!r}")
    version = section.get("version", "")
    if not isinstance(version, str) or not DOTTED.fullmatch(version):
        sys.stderr.write(
            f"plugin-bundle-record: {plugin}: version {version!r} is not dotted "
            "digits; not recorded\n"
        )
        return
    tarball = hashlib.sha256(path.read_bytes()).hexdigest()
    # JSON string escapes are valid TOML basic-string escapes.
    print(f"[plugin_bundles.{json.dumps(plugin)}]")
    print(f"version = {json.dumps(version)}")
    print(f"sha256 = {json.dumps(tarball)}")
    print(f"plugin_bin_sha256 = {json.dumps(plugin_bin)}")


if __name__ == "__main__":
    main()
