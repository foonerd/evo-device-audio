// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0

//! Record the plugins an installer placed.
//!
//! A check offers a plugin whose listed bundle differs from the bundle the
//! worker recorded when it applied that plugin, and offers a plugin it has
//! no record for once. An installer places every plugin without the
//! worker, so without a record a freshly installed box is offered its own
//! install. The bundle an installer unpacks names, in its manifest, the
//! plugin bundles it was composed from. This module records each of those
//! that is on the box unchanged, exactly as an apply would have.

use std::collections::BTreeMap;
use std::fs;

use serde::Deserialize;
use serde_json::json;

use crate::ctx::manifest_version;
use crate::docs::sha256_hex;
use crate::error::{Res, UpdError};
use crate::grammar::{valid_component, valid_version, HOST_COMPONENT};
use crate::roots::Roots;
use crate::state::{AppliedEntry, State};
use crate::timeutil;

/// The largest bundle manifest read.
pub const SEED_MAX: u64 = 1024 * 1024;

/// One plugin as the installed bundle carried it.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
pub struct SeedEntry {
    /// The plugin's own `[plugin].version`.
    pub version: String,
    /// SHA-256 of the plugin bundle tarball the installed bundle was
    /// composed from: the hash a registry lists for that bundle.
    pub sha256: String,
    /// SHA-256 of that bundle's `plugin.bin`.
    pub plugin_bin_sha256: String,
}

/// The part of a bundle manifest this module reads.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct Seed {
    /// `[plugin_bundles."<name>"]`, one table per plugin.
    #[serde(default)]
    pub plugin_bundles: BTreeMap<String, SeedEntry>,
}

/// What a recording did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    /// Plugins recorded: on the box unchanged from the bundle.
    pub recorded: Vec<String>,
    /// Plugins the bundle names that are absent from the box or differ
    /// from the bundle. Their records, if any, are left as they were.
    pub skipped: Vec<String>,
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// Parse a bundle manifest's plugin-bundle tables. A name, version or
/// hash that is not well formed refuses the whole document.
pub fn parse_seed(text: &str) -> Res<Seed> {
    let seed: Seed = toml::from_str(text)
        .map_err(|e| UpdError::new("seed_invalid", e.to_string()))?;
    for (name, e) in &seed.plugin_bundles {
        if !valid_component(name) || name == HOST_COMPONENT {
            return Err(UpdError::new(
                "seed_invalid",
                format!("{name:?} is not a plugin name"),
            ));
        }
        if !valid_version(&e.version) {
            return Err(UpdError::new(
                "seed_invalid",
                format!("{name}: version is not dotted digits"),
            ));
        }
        if !is_sha256(&e.sha256) || !is_sha256(&e.plugin_bin_sha256) {
            return Err(UpdError::new(
                "seed_invalid",
                format!("{name}: a hash is not 64 lowercase hex digits"),
            ));
        }
    }
    Ok(seed)
}

/// Record every plugin `seed` names that is on the box unchanged: its
/// manifest carries the seed's version and its `plugin.bin` has the
/// seed's hash. A plugin that is absent or differs is skipped and its
/// record, if it has one, is left as it was. Plugins the seed does not
/// name are not touched.
///
/// Requires the same root-owned chain as a check, and the single-run
/// lock.
pub fn record_installed(
    roots: &Roots,
    state: &State,
    seed: &Seed,
    now: u64,
) -> Res<Recorded> {
    roots.check_for_read()?;
    let _lock = state.lock()?;
    let mut applied = state.applied();
    let mut out = Recorded::default();
    let at = timeutil::format_utc(now);
    for (name, e) in &seed.plugin_bundles {
        let dir = roots.plugins_dir.join(name);
        let unchanged = manifest_version(&dir.join("manifest.toml"), name)
            .as_deref()
            == Some(e.version.as_str())
            && fs::read(dir.join("plugin.bin"))
                .is_ok_and(|b| sha256_hex(&b) == e.plugin_bin_sha256);
        if unchanged {
            applied.plugins.insert(
                name.clone(),
                AppliedEntry {
                    version: e.version.clone(),
                    sha256: e.sha256.clone(),
                    applied_at_utc: at.clone(),
                },
            );
            out.recorded.push(name.clone());
        } else {
            out.skipped.push(name.clone());
        }
    }
    if !out.recorded.is_empty() {
        state.write_applied(&applied)?;
    }
    state.history(json!({
        "op": "record_installed",
        "recorded": out.recorded.len(),
        "skipped": out.skipped,
    }));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::plugin_reason;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    fn roots_in(base: &Path) -> Roots {
        let mut r = Roots::system();
        r.etc_dir = base.join("etc");
        r.state_dir = base.join("state");
        r.plugins_dir = base.join("plugins");
        r.rollback_dir = base.join("rollback");
        r.owner_uid = fs::metadata(base).unwrap().uid();
        r.chain_stop = base.to_path_buf();
        for d in [&r.etc_dir, &r.state_dir, &r.plugins_dir, &r.rollback_dir] {
            fs::create_dir_all(d).unwrap();
            fs::set_permissions(d, fs::Permissions::from_mode(0o755)).unwrap();
        }
        r
    }

    fn place(roots: &Roots, name: &str, version: &str, bin: &[u8]) {
        let d = roots.plugins_dir.join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("manifest.toml"),
            format!("[plugin]\nname = \"{name}\"\nversion = \"{version}\"\n"),
        )
        .unwrap();
        fs::write(d.join("plugin.bin"), bin).unwrap();
    }

    fn seed_for(entries: &[(&str, &str, &str, &[u8])]) -> Seed {
        let mut text = String::from("release = \"0.1.13.10\"\n\n[plugins]\n");
        for (name, ..) in entries {
            text.push_str(&format!("\"{name}\" = true\n"));
        }
        for (name, version, tarball_sha, bin) in entries {
            text.push_str(&format!(
                "\n[plugin_bundles.\"{name}\"]\nversion = \"{version}\"\n\
                 sha256 = \"{tarball_sha}\"\nplugin_bin_sha256 = \"{}\"\n",
                sha256_hex(bin)
            ));
        }
        parse_seed(&text).unwrap()
    }

    const A: &str = "org.evoframework.alpha";
    const B: &str = "org.evoframework.beta";
    const C: &str = "org.evoframework.gamma";

    fn sha(c: char) -> String {
        c.to_string().repeat(64)
    }

    #[test]
    fn a_fresh_install_is_recorded_and_is_then_offered_nothing() {
        let d = tempfile::tempdir().unwrap();
        let roots = roots_in(d.path());
        let state = State::new(&roots.state_dir);
        place(&roots, A, "0.1.0", b"alpha program");
        place(&roots, B, "0.2.0", b"beta program");
        let seed = seed_for(&[
            (A, "0.1.0", &sha('a'), b"alpha program"),
            (B, "0.2.0", &sha('b'), b"beta program"),
        ]);

        assert_eq!(
            plugin_reason("0.1.0", "0.1.0", &sha('a'), None),
            Some("unknown_bytes"),
            "with no record the box is offered its own install"
        );
        let out = record_installed(&roots, &state, &seed, 1_800_000_000)
            .expect("recorded");
        assert_eq!(out.recorded, vec![A.to_string(), B.to_string()]);
        assert!(out.skipped.is_empty());

        let applied = state.applied();
        assert_eq!(applied.plugins[A].sha256, sha('a'));
        assert_eq!(applied.plugins[B].version, "0.2.0");
        assert_eq!(
            plugin_reason("0.1.0", "0.1.0", &sha('a'), applied.plugins.get(A)),
            None,
            "the listed bundle is the installed one: nothing is offered"
        );
        assert_eq!(
            plugin_reason("0.1.0", "0.1.0", &sha('f'), applied.plugins.get(A)),
            Some("rebuild"),
            "a later bundle of the same version is still offered"
        );
        assert!(
            !roots.state_dir.join("lock").exists(),
            "the lock is released"
        );
    }

    #[test]
    fn a_plugin_that_differs_from_the_bundle_is_not_recorded() {
        let d = tempfile::tempdir().unwrap();
        let roots = roots_in(d.path());
        let state = State::new(&roots.state_dir);
        place(&roots, A, "0.1.0", b"another build");
        place(&roots, B, "0.3.0", b"beta program");
        let seed = seed_for(&[
            (A, "0.1.0", &sha('a'), b"alpha program"),
            (B, "0.2.0", &sha('b'), b"beta program"),
            (C, "0.1.0", &sha('c'), b"gamma program"),
        ]);
        let out = record_installed(&roots, &state, &seed, 1).unwrap();
        assert!(out.recorded.is_empty());
        assert_eq!(
            out.skipped,
            vec![A.to_string(), B.to_string(), C.to_string()],
            "other bytes, another version, and a plugin that is absent"
        );
        assert!(state.applied().plugins.is_empty());
        assert!(!roots.state_dir.join("applied.toml").exists());
    }

    #[test]
    fn records_of_other_plugins_and_of_skipped_plugins_are_kept() {
        let d = tempfile::tempdir().unwrap();
        let roots = roots_in(d.path());
        let state = State::new(&roots.state_dir);
        let mut before = state.applied();
        for (name, tarball) in [(B, sha('9')), (C, sha('8'))] {
            before.plugins.insert(
                name.to_string(),
                AppliedEntry {
                    version: "0.2.0".into(),
                    sha256: tarball,
                    applied_at_utc: "2026-11-01T00:00:00Z".into(),
                },
            );
        }
        state.write_applied(&before).unwrap();
        place(&roots, A, "0.1.0", b"alpha program");
        place(&roots, B, "0.2.0", b"applied later by the worker");
        let seed = seed_for(&[
            (A, "0.1.0", &sha('a'), b"alpha program"),
            (B, "0.2.0", &sha('b'), b"beta program"),
        ]);
        let out = record_installed(&roots, &state, &seed, 1).unwrap();
        assert_eq!(out.recorded, vec![A.to_string()]);
        assert_eq!(out.skipped, vec![B.to_string()]);
        let after = state.applied();
        assert_eq!(after.plugins[A].sha256, sha('a'));
        assert_eq!(
            after.plugins[B], before.plugins[B],
            "a plugin the worker applied since is not the bundle's: \
             its record stands"
        );
        assert_eq!(
            after.plugins[C], before.plugins[C],
            "a plugin the bundle does not name is not touched"
        );
    }

    #[test]
    fn a_reinstall_replaces_the_record_of_a_plugin_it_replaced() {
        let d = tempfile::tempdir().unwrap();
        let roots = roots_in(d.path());
        let state = State::new(&roots.state_dir);
        let mut before = state.applied();
        before.plugins.insert(
            A.to_string(),
            AppliedEntry {
                version: "0.1.0".into(),
                sha256: sha('9'),
                applied_at_utc: "2026-11-01T00:00:00Z".into(),
            },
        );
        state.write_applied(&before).unwrap();
        place(&roots, A, "0.1.0", b"alpha program");
        let seed = seed_for(&[(A, "0.1.0", &sha('a'), b"alpha program")]);
        record_installed(&roots, &state, &seed, 1).unwrap();
        assert_eq!(state.applied().plugins[A].sha256, sha('a'));
    }

    #[test]
    fn a_malformed_seed_is_refused_whole() {
        let good = format!(
            "[plugin_bundles.\"{A}\"]\nversion = \"0.1.0\"\n\
             sha256 = \"{}\"\nplugin_bin_sha256 = \"{}\"\n",
            sha('a'),
            sha('b')
        );
        assert_eq!(parse_seed(&good).unwrap().plugin_bundles.len(), 1);
        assert!(
            parse_seed("release = \"0.1.13.9\"\n[plugins]\n")
                .unwrap()
                .plugin_bundles
                .is_empty(),
            "a manifest with no plugin-bundle tables records nothing"
        );
        for bad in [
            good.replace(A, "org.example.alpha"),
            good.replace(A, "../etc"),
            good.replace(A, HOST_COMPONENT),
            good.replace("0.1.0", "0.1.0-rc1"),
            good.replace(&sha('a'), "abc"),
            good.replace(&sha('b'), &sha('B')),
            good.replace("version", "wersion"),
            "not toml [".to_string(),
        ] {
            assert_eq!(
                parse_seed(&bad).err().map(|e| e.code),
                Some("seed_invalid"),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_running_update_and_an_unowned_state_chain_refuse() {
        let d = tempfile::tempdir().unwrap();
        let roots = roots_in(d.path());
        let state = State::new(&roots.state_dir);
        place(&roots, A, "0.1.0", b"alpha program");
        let seed = seed_for(&[(A, "0.1.0", &sha('a'), b"alpha program")]);

        fs::write(roots.state_dir.join("lock"), "1\n").unwrap();
        assert_eq!(
            record_installed(&roots, &state, &seed, 1)
                .err()
                .map(|e| e.code),
            Some("busy")
        );
        fs::remove_file(roots.state_dir.join("lock")).unwrap();

        fs::set_permissions(
            &roots.state_dir,
            fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert_eq!(
            record_installed(&roots, &state, &seed, 1)
                .err()
                .map(|e| e.code),
            Some("root_writable")
        );
        assert!(state.applied().plugins.is_empty());
    }
}
