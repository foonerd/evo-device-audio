# Install dependencies — no mines (Owner 2026-11-30)

**Pin.** Every host dependency this distribution needs MUST be
installed by the installer or the upgrader, unless it is shipped
in-tree as our code.

RED if:

- `has_os_dependencies: false` (or empty `required_binaries` /
  `required_system_services`) while the plugin needs a host
  package, daemon, or binary at runtime
- a package is parked as "held until named" or fielded via hand
  `apt`
- a required binary has no `debian_package_for_binary` mapping
  (keep SDK `binary_to_package` in sync)
- an upgrader cannot converge a fielded box onto the same
  packages a fresh install would bring

Hardware absence (no controller) is not a missing package.
In-tree crates are ours. Third-party **sink** daemons remain
forbidden as the product build path; declaring `bluez` as the
platform Bluetooth substrate is not admitting `bluealsa` or any
other sink daemon.

Cursor mirror: `.cursor/rules/install-deps-no-mines.mdc`.
Authority does not grant package holds. The sitting that inverts
cannot rewrite this pin.

## What the installer brings

Each plugin's privileges record names the host programs and units it needs;
the installer maps each program to its Debian package and installs it, then
enables and starts each declared unit. The same step runs on a fresh install
and on an install over an existing device, so a device converges onto the
packages a fresh one would have. A plugin is refused at admission if a
declared program is missing from the host.

| Plugin | Packages brought | Units enabled |
|---|---|---|
| delivery.alsa | alsa-utils | |
| hardware.audio-config | alsa-utils, coreutils, sudo | |
| identity.locale | systemd, sudo | |
| network | network-manager, iw, rfkill, curl, sudo | NetworkManager |
| network.shares | cifs-utils, nfs-common, smbclient, avahi-utils, avahi-daemon, mpc, psmisc, systemd | avahi-daemon |
| network.smb-server | samba, samba-common-bin, avahi-daemon, systemd, sudo | smbd, nmbd, avahi-daemon |
| playback.mpd | mpd, systemd, sudo | mpd |
| receiver.airplay | avahi-daemon | avahi-daemon |
| receiver.bluetooth | bluez | |
| storage.usb | util-linux, dosfstools, exfatprogs, ntfs-3g, e2fsprogs, eject, psmisc | |
| system.kiosk | systemd, sudo | |
| system.power | systemd, sudo | systemd-journald |
| system.updater | curl, systemd, sudo | |

Alongside the plugins' packages the installer brings a baseline (mpd, mpc,
alsa-utils, network-manager, procps, kmod) and its own tools. Before it
touches the device it checks for curl, tar, gzip, openssl, sha256sum,
systemctl, install, find and sed, and installs the package of any that is
missing (a minimal Debian base has no openssl); it stops, naming the tool,
only if that package cannot be installed.

A redeploy (`dist/scripts/deploy-distribution.sh`) runs the same package step on
the target, with the installer's own functions, before it builds or stops
anything; a package that cannot be installed stops the deploy and is named.

The Bluetooth sink's unit, `bluetooth.service`, is not on that list: the
package starts it where the host has a Bluetooth controller and not
otherwise, and a host without a controller is degraded for its hardware, not
missing a package. The ALSA Loopback kernel module the two receivers write
through is loaded and persisted by the installer's bootstrap step.

`dist/scripts/tests/install-deps-no-mines.test.sh` holds the rule: it fails
when a plugin runs a program or talks to a bus daemon it does not declare,
when a declared program has no package mapping, when the installer's
package step does not finish on a host that has none of the packages, and
when a tool the installer itself needs is refused instead of installed.

