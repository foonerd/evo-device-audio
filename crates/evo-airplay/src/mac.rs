// Copyright (c) 2026 Stefan Arentz; modifications (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0 AND MIT
//! MAC address discovery via `/sys/class/net`.
//!
//! The MAC is the AirPlay `deviceid` advertised in mDNS and reported in
//! `GET /info`.

use std::fs;
use std::path::Path;

pub fn parse(s: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = s.trim().split(':');
    for byte in &mut mac {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(mac)
}

/// Whether a MAC is universally administered: the address a manufacturer
/// gave a network card, as opposed to one a system made up (an access point's
/// virtual interface, a bridge, a container). Bit 1 of the first octet is
/// clear.
fn is_universal(mac: &[u8; 6]) -> bool {
    mac[0] & 0x02 == 0
}

/// The MAC that names this device: that of a non-loopback interface with a
/// non-zero address, preferring a universally administered one (it does not
/// depend on whether a virtual interface happens to be up), then one whose
/// interface is operationally up, then the first by interface name.
pub fn discover() -> Option<[u8; 6]> {
    discover_in(Path::new("/sys/class/net"))
}

fn discover_in(net_dir: &Path) -> Option<[u8; 6]> {
    let mut candidates: Vec<(String, [u8; 6], bool)> = Vec::new();
    let entries = fs::read_dir(net_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "lo" {
            continue;
        }
        let Some(mac) = fs::read_to_string(entry.path().join("address"))
            .ok()
            .as_deref()
            .and_then(parse)
        else {
            continue;
        };
        if mac == [0u8; 6] {
            continue;
        }
        let up = fs::read_to_string(entry.path().join("operstate"))
            .map(|s| s.trim() == "up")
            .unwrap_or(false);
        candidates.push((name, mac, up));
    }
    candidates.sort_by(|a, b| {
        let key = |c: &(String, [u8; 6], bool)| {
            (!is_universal(&c.1), !c.2, c.0.clone())
        };
        key(a).cmp(&key(b))
    });
    candidates.first().map(|(_, mac, _)| *mac)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mac() {
        assert_eq!(
            parse("aa:bb:cc:dd:ee:ff\n"),
            Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff])
        );
        assert_eq!(
            parse("00:11:22:33:44:55"),
            Some([0, 0x11, 0x22, 0x33, 0x44, 0x55])
        );
        assert_eq!(parse("not-a-mac"), None);
        assert_eq!(parse("aa:bb:cc:dd:ee"), None);
        assert_eq!(parse("aa:bb:cc:dd:ee:ff:00"), None);
    }

    #[test]
    fn prefers_up_interface_and_skips_loopback() {
        let dir = std::env::temp_dir()
            .join(format!("openairplay-mac-test-{}", std::process::id()));
        let make = |name: &str, addr: &str, state: &str| {
            let d = dir.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("address"), addr).unwrap();
            fs::write(d.join("operstate"), state).unwrap();
        };
        make("lo", "00:00:00:00:00:00", "unknown");
        make("eth0", "aa:00:00:00:00:01", "down");
        make("wlan0", "aa:00:00:00:00:02", "up");
        assert_eq!(discover_in(&dir), Some([0xaa, 0, 0, 0, 0, 2]));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A directory of interfaces for one test: `(name, address, operstate)`.
    fn interfaces(
        test: &str,
        list: &[(&str, &str, &str)],
    ) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("evo-airplay-mac-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (name, addr, state) in list {
            let d = dir.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("address"), addr).unwrap();
            fs::write(d.join("operstate"), state).unwrap();
        }
        dir
    }

    const AP: &str = "da:3a:dd:18:d6:74"; // locally administered, sorts first
    const ETH: &str = "d8:3a:dd:b8:d6:73"; // universally administered
    const ETH_MAC: [u8; 6] = [0xd8, 0x3a, 0xdd, 0xb8, 0xd6, 0x73];

    #[test]
    fn a_manufacturers_address_wins_over_a_locally_administered_one_that_is_up()
    {
        // the access point's virtual interface comes up before or after the
        // receiver starts: the id must not depend on which
        for ap in ["up", "unknown", "down"] {
            let dir = interfaces(
                "universal",
                &[
                    ("lo", "00:00:00:00:00:00", "unknown"),
                    ("ap0", AP, ap),
                    ("eth0", ETH, "up"),
                ],
            );
            assert_eq!(discover_in(&dir), Some(ETH_MAC), "ap0 is {ap}");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn a_manufacturers_address_is_chosen_even_when_its_interface_is_down() {
        // the id names the device, not the state of one cable
        let dir =
            interfaces("down", &[("ap0", AP, "up"), ("eth0", ETH, "down")]);
        assert_eq!(discover_in(&dir), Some(ETH_MAC));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn among_manufacturers_addresses_the_up_one_and_then_the_first_name_wins() {
        let dir = interfaces(
            "among",
            &[
                ("eth0", ETH, "down"),
                ("wlan0", "d8:3a:dd:b8:d6:74", "up"),
                ("ap0", AP, "up"),
            ],
        );
        assert_eq!(
            discover_in(&dir),
            Some([0xd8, 0x3a, 0xdd, 0xb8, 0xd6, 0x74])
        );
        fs::remove_dir_all(&dir).unwrap();
        let dir = interfaces(
            "names",
            &[
                ("wlan0", "d8:3a:dd:b8:d6:74", "down"),
                ("eth0", ETH, "down"),
            ],
        );
        assert_eq!(discover_in(&dir), Some(ETH_MAC));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn with_only_locally_administered_addresses_the_choice_is_as_it_was() {
        let dir = interfaces(
            "local",
            &[("ap0", AP, "down"), ("br0", "02:42:ac:11:00:02", "up")],
        );
        assert_eq!(discover_in(&dir), Some([0x02, 0x42, 0xac, 0x11, 0, 2]));
        fs::remove_dir_all(&dir).unwrap();
        let dir = interfaces(
            "local-down",
            &[("ap0", AP, "down"), ("br0", "02:42:ac:11:00:02", "down")],
        );
        assert_eq!(
            discover_in(&dir),
            Some([0xda, 0x3a, 0xdd, 0x18, 0xd6, 0x74])
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_interface_with_an_address_is_no_address() {
        let dir = interfaces(
            "none",
            &[
                ("lo", "00:00:00:00:00:00", "unknown"),
                ("dummy0", "00:00:00:00:00:00", "down"),
            ],
        );
        assert_eq!(discover_in(&dir), None);
        fs::remove_dir_all(&dir).unwrap();
    }
}
