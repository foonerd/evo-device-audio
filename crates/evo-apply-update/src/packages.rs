// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0

//! What a bundle needs from the host, read before the bundle is swapped in.
//!
//! A plugin's `privileges.yaml` names the host programs it needs. The
//! installer brings the packages that provide them; the updater does not
//! install packages (the helper runs no package manager). So before a new
//! bundle replaces the running one, the programs its record names are looked
//! for on the host, and the apply is refused, with the package named, when one
//! is missing. The running bundle is then untouched: an apply that the steward
//! would refuse at admission is never started.
//!
//! The table is the installer's own program-to-package map
//! (`debian_package_for_binary` in `dist/scripts/evo-install.sh`); a test in
//! `dist/scripts/tests/install-deps-no-mines.test.sh` fails when the two
//! differ for any program a plugin declares.

/// Program name to the Debian package that provides it.
pub const BINARY_PACKAGES: &[(&str, &str)] = &[
    ("aplay", "alsa-utils"),
    ("amixer", "alsa-utils"),
    ("mpc", "mpc"),
    ("mpd", "mpd"),
    ("curl", "curl"),
    ("ffmpeg", "ffmpeg"),
    ("systemctl", "systemd"),
    ("timedatectl", "systemd"),
    ("hostnamectl", "systemd"),
    ("journalctl", "systemd"),
    ("systemd-run", "systemd"),
    ("systemd-mount", "systemd"),
    ("systemd-umount", "systemd"),
    ("nmcli", "network-manager"),
    ("iw", "iw"),
    ("rfkill", "rfkill"),
    ("smbclient", "smbclient"),
    ("mount.cifs", "cifs-utils"),
    ("mount.nfs", "nfs-common"),
    ("showmount", "nfs-common"),
    ("fuser", "psmisc"),
    ("visudo", "sudo"),
    ("bluetoothctl", "bluez"),
    ("avahi-browse", "avahi-utils"),
    ("avahi-daemon", "avahi-daemon"),
    ("smbd", "samba"),
    ("nmbd", "samba"),
    ("testparm", "samba-common-bin"),
    ("smbpasswd", "samba-common-bin"),
    ("sudo", "sudo"),
    ("tee", "coreutils"),
    ("cat", "coreutils"),
    ("lsblk", "util-linux"),
    ("findmnt", "util-linux"),
    ("blockdev", "util-linux"),
    ("fsck.vfat", "dosfstools"),
    ("fsck.exfat", "exfatprogs"),
    ("ntfs-3g", "ntfs-3g"),
    ("ntfsfix", "ntfs-3g"),
    ("e2fsck", "e2fsprogs"),
    ("eject", "eject"),
];

/// The package that provides `binary`, if the table knows it.
pub fn package_for(binary: &str) -> Option<&'static str> {
    BINARY_PACKAGES
        .iter()
        .find(|(b, _)| *b == binary)
        .map(|(_, p)| *p)
}

/// The program names a `privileges.yaml` lists under `required_binaries:`,
/// read the way the installer reads them (a `- name:` line inside that
/// top-level block).
pub fn declared_binaries(privileges: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_block = false;
    for line in privileges.lines() {
        if line.starts_with("required_binaries:") {
            in_block = true;
            continue;
        }
        let top_level = line
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
        if in_block && top_level {
            in_block = false;
        }
        if !in_block {
            continue;
        }
        if let Some(rest) = line.trim_start().strip_prefix("- name:") {
            let name = rest.trim().trim_matches(|c| c == '"' || c == '\'');
            if !name.is_empty() {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// One program a bundle needs that the host does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    /// The program.
    pub binary: String,
    /// The package that provides it, when the table knows.
    pub package: Option<&'static str>,
}

/// The programs the record names that `present` says the host lacks. Names
/// that begin `evo-` are this distribution's own wrappers, delivered with the
/// host files and not by a package; they are not asked about here.
pub fn missing(
    privileges: &str,
    present: &dyn Fn(&str) -> bool,
) -> Vec<Missing> {
    declared_binaries(privileges)
        .into_iter()
        .filter(|b| !b.starts_with("evo-"))
        .filter(|b| !present(b))
        .map(|b| Missing {
            package: package_for(&b),
            binary: b,
        })
        .collect()
}

/// The sentence a refusal carries: every missing program, with its package.
pub fn describe(missing: &[Missing]) -> String {
    let parts: Vec<String> = missing
        .iter()
        .map(|m| match m.package {
            Some(p) => format!("{} (package {p})", m.binary),
            None => m.binary.clone(),
        })
        .collect();
    format!(
        "the new bundle needs {}, which this device does not have; the installer brings what is missing: run it, then apply again",
        parts.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORD: &str = "schema_version: \"1.0\"\nhas_os_dependencies: true\n\ncapability_intent:\n  - id: x\n    need: a - name: not-a-binary\n\nrequired_binaries:\n  # a comment\n  - name: sudo\n    min_version: \"1.9\"\n    failure_mode: refuse to admit; - name: nope\n  - name: \"fuser\"\n  - name: evo-usb-mount\n\nrequired_kernel_modules:\n  - name: snd_aloop\n\nrequired_system_services:\n  - avahi-daemon.service\n";

    #[test]
    fn the_programs_are_read_from_the_required_binaries_block_only() {
        assert_eq!(
            declared_binaries(RECORD),
            vec!["sudo", "fuser", "evo-usb-mount"]
        );
        assert!(declared_binaries("required_binaries: []\n").is_empty());
        assert!(declared_binaries("p: 1").is_empty());
    }

    #[test]
    fn a_missing_program_is_named_with_its_package() {
        let have = |b: &str| b == "sudo";
        let m = missing(RECORD, &have);
        assert_eq!(
            m,
            vec![Missing {
                binary: "fuser".into(),
                package: Some("psmisc")
            }]
        );
        assert!(describe(&m).contains("fuser (package psmisc)"));
    }

    #[test]
    fn our_own_wrappers_are_not_a_package_and_are_not_asked_about() {
        let have = |b: &str| b == "sudo" || b == "fuser";
        assert!(missing(RECORD, &have).is_empty());
    }

    #[test]
    fn a_program_the_table_does_not_know_is_still_refused_by_name() {
        let m =
            missing("required_binaries:\n  - name: frobnicate\n", &|_| false);
        assert_eq!(
            m,
            vec![Missing {
                binary: "frobnicate".into(),
                package: None
            }]
        );
        assert!(describe(&m).contains("frobnicate, which"));
        assert!(describe(&m).contains("the installer brings"));
    }

    #[test]
    fn a_stocked_host_has_nothing_missing() {
        assert!(missing(RECORD, &|_| true).is_empty());
    }

    #[test]
    fn the_table_has_no_program_twice() {
        let mut names: Vec<&str> =
            BINARY_PACKAGES.iter().map(|(b, _)| *b).collect();
        names.sort_unstable();
        let n = names.len();
        names.dedup();
        assert_eq!(n, names.len());
    }
}
