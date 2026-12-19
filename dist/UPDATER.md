# The in-app updater

The device updates its own plugins, and the host files they rely on, from
the artefacts plane, from the operator's surface. Nothing is installed
that a signed document and a hash did not name.

## What the operator can do

The `system.updater` shelf (plugin `org.evoframework.system.updater`)
answers six verbs, each with `v: 1`:

| Verb | Gate | What it does |
|---|---|---|
| `updater.check` | `write:system_admin` | Starts a check of the recorded channel's registry. |
| `updater.apply { component, version }` | `write:system_admin` | Applies one offered component: a plugin, or `evo-host-files`. |
| `updater.channel.set { channel }` | `write:system_admin` | Records `alpha`, `test` or `production`. |
| `updater.status` | read | Channel, state, last run, last inventory. |
| `updater.history { limit? }` | read | The last runs, newest first (at most 50). |
| `updater.channel.get` | read | The recorded channel (`production` until set). |

A verb that starts work answers at once with `accepted`. Poll
`updater.status`: `starting`, then `checked`, `applying`, `applied`,
`refused` or `rolled_back`. A refusal carries `error.code`.

A check offers a plugin that is installed and listed when the listed
version is newer, or the same version with different bytes than the
last bundle this updater recorded (`reason` `newer`, `rebuild`; a plugin it
has no record for is offered once as `unknown_bytes`). The updater records
a plugin when it applies it, and an install records the plugins it placed
(see "Installing the helper"), so a freshly installed box is offered
nothing until the channel lists a later bundle. Host files are offered
with no installed record, a newer release, a changed carrier, or a missing
or different wrapper. Downgrades are never offered. A plugin that is not
installed is not offered.

## Who may start it

The three verbs that start work are writes at `system_admin`, so they
follow the household protection level, as the backup, timezone and power
verbs do. Under "This is a home player" and "Everyday use" an unpaired
client on the LAN may start a check, record a channel or start an apply.
From "Visitors can play" up they are refused with
`household_policy_locked`, and the three reads stay open. What an apply can
install is bounded by the signed documents and hashes, not by who asked.

## What an apply does

1. Fetches the bundle named by the signed registry, from under the
   configured base URL only, and checks its SHA-256.
2. Unpacks it into a root-owned scratch directory, refusing paths that
   leave the tree and any link, and checks the manifest names the requested
   plugin and version.
3. Reads the bundle's `privileges.yaml` and looks on the device for every
   program it names under `required_binaries` (the wrappers the host files
   deliver, whose names begin `evo-`, excepted). If one is missing the apply
   is refused as `host_package_missing`, naming the program and the package
   that provides it, and nothing else happens: the installed bundle, its
   state and the rollback copies are as they were. The updater installs no
   package; the installer brings it, and the apply is asked again.
4. Copies the installed bundle to `/opt/evo/rollback/<plugin>-<utc>/`
   (the newest two are kept).
5. Replaces `/opt/evo/plugins/<plugin>` by rename and restarts `evo`.
6. Waits for the plugin to be admitted again. If it is not, the previous
   bundle is put back, `evo` is restarted, and the run ends `rolled_back`.

Nothing under `/var/lib/evo/plugins/<plugin>` (plugin `state/` and
`credentials/`) is read, written, moved or removed.

Applying the host files installs the wrappers (`/usr/local/bin/evo-*`) and
sudoers drop-ins (`/etc/sudoers.d/evo-*`) named by the signed
`host-files.toml`, each only if its name is on the box's allow list, each
sudoers file only after `visudo -cf`. Then it writes
`/var/lib/evo/installed.toml` (`release`, `architecture`, `built_at_utc`)
from that signed document. Replaced files are kept in
`/opt/evo/rollback/hostfiles-<utc>/` (the newest two are kept).

## How it is built

- **`evo-apply-update`** (`/usr/local/bin`, root) is the only thing the
  service user may run as root. It accepts `check`,
  `apply <component> <version>` and `channel <alpha|test|production>`,
  refuses anything else, writes nothing, and starts one instance of the
  `evo-apply-update@.service` unit.
- **The worker** (`/usr/libexec/evo-apply-update/`) is that unit's process.
  It runs as root outside the steward's sandbox, so a restart of `evo`
  does not stop it. It is not in any sudoers grant.
- **State** is `/var/lib/evo-updater/` (`root:root`, world-readable):
  `channel`, `status.json`, `inventory.json`, `history.jsonl`,
  `applied.toml`.
- **Configuration and trust** are under `/etc/evo-updater/`:
  `updater.toml` (`base_url`, optional `ca_file`), `allow.toml` and
  `trust.d/` (Ed25519 keys with a `.meta.toml` naming the plugin names each
  may sign for). The worker takes nothing from `/etc/evo` or `/var/lib/evo`,
  and refuses to run unless every directory it relies on, and every parent
  of it, is owned by root and not writable by group or other.
- **Across an install.** `--mode=reinstall` (with or without `--keep-music`)
  and `--mode=wipe-config` remove `/etc/evo-updater` and
  `/var/lib/evo-updater` with the rest: the shipped `updater.toml` is
  written again, the channel is `production` until set, the history is
  empty, and the plugins of the fresh install are recorded.
  `--mode=upgrade` and `--mode=wipe-user-data` keep both directories.

A registry or host-files document is accepted only if its detached Ed25519
signature verifies under a key in `trust.d`, that key may sign for the
names in it, the key's fingerprint is the one the document pins, and the
document has not expired.

## Installing the helper

`bootstrap.sh` places the helper (step 1j; skip with
`EVO_INSTALL_UPDATER=0`). On a box installed before the updater, run as
root:

    dist/scripts/install-updater.sh --dist dist --bin-dir <dir with the two
        binaries> --service-user <service user> [--fix-opt-ownership]

`--fix-opt-ownership` makes `/opt/evo`, `/opt/evo/bin` and
`/opt/evo/plugins` root-owned, which the worker requires. The helper cannot
update itself: its trust, allow list and unit are placed only by the
installer. A new shelf (a plugin that stocks a shelf the box's catalogue
does not have) also comes from the installer, which places the catalogue.

A distribution bundle composed from published pieces names, in its
`bundle-manifest.toml`, each plugin bundle it was composed from:

    [plugin_bundles."<plugin name>"]
    version = "<the plugin's own version>"
    sha256 = "<SHA-256 of the plugin bundle tarball, as a registry lists it>"
    plugin_bin_sha256 = "<SHA-256 of its plugin.bin>"

Once the helper is placed, `install-updater.sh` runs the worker once as
`evo-apply-update-worker --record-installed <bundle-manifest.toml>`. The
worker records in `applied.toml` each named plugin that is on the box with
that version and that `plugin.bin`, as if it had applied it. A plugin that
is absent or differs is not recorded and keeps the record it had. A bundle
built from a source tree names no plugin bundles and records nothing; a
recording that fails is reported and does not fail the install.

## Publishing

`scripts/release/write-update-lists.sh` writes and signs everything a check
reads for one channel, for every triple the plane ships:

```
registries/evo-audio-<channel>/<triple>/registry.toml    registry.sig
registries/evo-audio-<channel>/<triple>/host-files.toml  host-files.sig
host-files/<cut>/<triple>/evo-host-files-<cut>-<triple>.tar.gz
```

It runs whenever a channel pointer moves, on the artefacts checkout that
holds the moved pointer file (`channels/<channel>.toml`), so the lists and
the pointer are published in one commit. The registry lists the plugin
bundles the pointer file names. The host-files document and its carrier are
those of the cut the pointer file names for `evo-device-audio`, read from
the source tree at that cut's tag: its wrappers and sudoers files, its
allow list and its plugin ship list. A pointer file that names no cut for
`evo-device-audio` gets a registry and no host-files document.

Both documents carry an expiry (90 days unless `--valid-days` says
otherwise) and a device refuses a document that has expired, so a channel's
lists are also written again on a schedule: a scheduled run passes
`--only-if-expiring-within <days>` and writes only when a list is missing
or has no more than that left. Each
document pins the key that signed it, the plugin signing key. Every document
is written, signed and verified before any of them reaches the checkout, and
a refusal leaves the checkout as it was.

The two generators the script runs can be run alone:
`scripts/release/generate-registry.py` writes one registry, and
`scripts/release/generate-host-files.py` writes the host-files carrier and
`host-files.toml` for one release and triple from the files
`dist/etc-updater/allow.toml` names, byte-reproducibly. Neither signs.
