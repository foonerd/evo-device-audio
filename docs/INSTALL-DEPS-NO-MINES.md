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
