// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0

//! What the release scripts publish for a channel is what a device
//! accepts.
//!
//! `scripts/release/test-write-update-lists.sh` writes a plane with the
//! publishing script (`write-update-lists.sh`) and checks it from the
//! publisher's side. This test reads the same plane with the functions the
//! worker uses for a check: the trust directory loader, the two document
//! parsers, the signature and expiry check, and the allow list.

use std::path::{Path, PathBuf};
use std::process::Command;

use evo_apply_update::docs::{
    parse_host_files, parse_registry, sha256_hex, verify_document, Allow,
};
use evo_apply_update::timeutil::parse_utc;
use evo_apply_update::trust::TrustStore;

/// The moment the script under test wrote its documents.
const WRITTEN_AT: &str = "2026-12-01T10:00:00Z";
const CUT: &str = "9.9.9.1";
const TRIPLES: [(&str, &str); 3] = [
    ("aarch64-unknown-linux-gnu", "aarch64"),
    ("x86_64-unknown-linux-gnu", "x86_64"),
    ("armv7-unknown-linux-gnueabihf", "armv7"),
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

/// The file on the plane a published URL names.
fn on_plane(plane: &Path, url: &str) -> Vec<u8> {
    let rel = url
        .strip_prefix("https://plane.example/main/")
        .unwrap_or_else(|| panic!("{url} is not under the plane's base URL"));
    std::fs::read(plane.join(rel))
        .unwrap_or_else(|e| panic!("{rel} is not on the plane: {e}"))
}

#[test]
fn a_device_accepts_the_lists_the_release_scripts_publish() {
    let repo = repo_root();
    let kept = tempfile::tempdir().unwrap();
    let ran = Command::new("bash")
        .arg(repo.join("scripts/release/test-write-update-lists.sh"))
        .arg("--keep")
        .arg(kept.path())
        .output()
        .expect("bash runs the publishing test");
    assert!(
        ran.status.success(),
        "the publishing test failed:\n{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );

    let plane = kept.path().join("plane");
    let trust = TrustStore::load(&kept.path().join("trust.d")).unwrap();
    let allow = Allow::load(&repo.join("dist/etc-updater/allow.toml")).unwrap();
    let now = parse_utc(WRITTEN_AT).unwrap();

    for (triple, arch) in TRIPLES {
        let dir = plane.join(format!("registries/evo-audio-test/{triple}"));

        let body = std::fs::read(dir.join("registry.toml")).unwrap();
        let sig = std::fs::read(dir.join("registry.sig")).unwrap();
        let registry = parse_registry(&body).unwrap();
        let verified = verify_document(
            &trust,
            &body,
            &sig,
            &registry.registry.public_key_fingerprint,
            &registry.registry.expires_at,
            "org.evoframework.registry",
            now,
        )
        .unwrap_or_else(|e| panic!("{triple} registry refused: {e:?}"));
        assert_eq!(registry.plugins.len(), 2, "{triple}");
        for plugin in &registry.plugins {
            assert!(verified.key.allows(&plugin.name), "{}", plugin.name);
            assert_eq!(plugin.architectures, [triple], "{}", plugin.name);
            assert_eq!(plugin.versions.len(), 1, "{}", plugin.name);
            let listed = &plugin.versions[0];
            assert_eq!(
                sha256_hex(&on_plane(&plane, &listed.url)),
                listed.sha256,
                "{} {triple}",
                plugin.name
            );
        }

        let body = std::fs::read(dir.join("host-files.toml")).unwrap();
        let sig = std::fs::read(dir.join("host-files.sig")).unwrap();
        let host = parse_host_files(&body).unwrap();
        verify_document(
            &trust,
            &body,
            &sig,
            &host.host.public_key_fingerprint,
            &host.host.expires_at,
            "org.evoframework.host-files",
            now,
        )
        .unwrap_or_else(|e| panic!("{triple} host-files refused: {e:?}"));
        assert_eq!(host.host.release, CUT);
        assert_eq!(host.host.architecture, arch);
        assert!(parse_utc(&host.host.built_at_utc).is_some());
        assert_eq!(
            sha256_hex(&on_plane(&plane, &host.host.url)),
            host.host.sha256,
            "{triple} carrier"
        );
        assert_eq!(host.files.len(), allow.file.len(), "{triple}");
        for file in &host.files {
            assert!(
                allow.find(&file.kind, &file.name).is_some(),
                "{} {} is not on the allow list",
                file.kind,
                file.name
            );
        }

        // The same documents, read after they expire, are refused.
        let expired = parse_utc(&host.host.expires_at).unwrap() + 1;
        assert!(verify_document(
            &trust,
            &body,
            &sig,
            &host.host.public_key_fingerprint,
            &host.host.expires_at,
            "org.evoframework.host-files",
            expired,
        )
        .is_err());
    }
}
