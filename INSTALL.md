# Installing evo-device-audio

Operator install guide. Copy the commands as they appear.

The install runs on the target device itself. You do not need a build machine, a compiler, or a network share. All you need is a working internet connection on the device.

## Supported hosts

- **Raspberry Pi** running Raspberry Pi OS (Debian trixie image or newer).
- **Any x86_64 host** running Debian 13 (trixie) or newer.

The installer detects the architecture (`aarch64` or `x86_64`) and downloads the matching bundle automatically.

## Prerequisites (HARD REQUIREMENTS)

**`curl` and `sudo` MUST be installed on the device before you can run the installer.** They are not optional. The installer cannot bootstrap them itself — the online install one-liner is `curl … | sudo bash`, which fails at the very first step if either command is missing.

Check both are present:

```bash
command -v curl && command -v sudo
```

If that prints two paths (e.g. `/usr/bin/curl` and `/usr/bin/sudo`), you are ready — skip to [Install](#install).

If it prints nothing, or only one path, follow the path below that matches your OS image.

### Path A — Raspberry Pi OS

Both `curl` and `sudo` ship in the standard Raspberry Pi OS image. The check above should already pass. If for any reason it does not, run (as the `pi` user or your equivalent):

```bash
sudo apt-get update
sudo apt-get install -y curl sudo
```

### Path B — Minimal Debian install (neither is present)

A minimal Debian install ships without either command. You must install them before the installer will run.

Log in **at the console** as `root`, using the root password you set during the OS install. Then run:

```bash
apt-get update
apt-get install -y curl sudo
```

That is the whole prerequisite step. When it finishes, log out of the root console and log back in as your ordinary user account.

If your ordinary user account was created during the OS install with sudo-group membership (the default for Debian's guided install), you are done. If not, add it now (still as root):

```bash
usermod -aG sudo <your-user-account>
```

Log out and log back in as your ordinary user for the group change to take effect.

Re-run the prerequisite check before continuing:

```bash
command -v curl && command -v sudo
```

Both paths must print. Do not proceed to [Install](#install) until they do.

## Install

From your ordinary user account, run:

```bash
curl -fsSL https://raw.githubusercontent.com/foonerd/evo-device-audio/v0.1.13.10/dist/scripts/evo-install.sh | sudo bash
```

The installer downloads the signed bundle from the artefacts repo's **GitHub Release** (not from a git path). Default is `https://github.com/foonerd/evo-device-audio-artefacts/releases/download/v0.1.13.10`, the release of the cut this installer belongs to; the Latest pointer is not used. The tarball is larger than GitHub's 100 MB git limit, so it is not stored as a blob on `main`. Pin a cut with `EVO_BUNDLE_URL_BASE=https://github.com/foonerd/evo-device-audio-artefacts/releases/download/<tag>` and `EVO_BUNDLE_VERSION=0.1.13`.

The installer:

1. Downloads the signed bundle for your architecture.
2. Verifies the ed25519 signature against the shipped public key.
3. Installs binaries, systemd units, sudoers drop-ins, and the reference ALSA + MPD configuration.
4. Applies any missing runtime packages (`mpd`, `alsa-utils`, `samba`, and similar) automatically via `apt-get`.
5. Enables and starts `evo.service`.

Expect roughly **2 minutes** with a warm apt cache, **5 minutes** on a fresh minimal image where every runtime package is fetched for the first time.

When it finishes you should see:

```
=== evo-install.sh install complete ===
Service active. 19 plugins admitted.
```

## Verify

Check the service is up:

```bash
sudo systemctl status evo
```

Look for `Active: active (running)`. If it reads `Active: activating` for more than 30 seconds, something is wrong — see [Troubleshooting](#troubleshooting).

Tail the journal to watch the service behave:

```bash
sudo journalctl -u evo -f
```

Press `Ctrl+C` to stop tailing.

## Re-install and wipe modes

If a device is already installed and you want to start over:

| Mode | Command | What it does |
|---|---|---|
| `install` (default) | `curl -fsSL <URL> \| sudo bash` | First-time install. Refuses if already installed. |
| `reinstall` | `curl -fsSL <URL> \| sudo bash -s -- --mode=reinstall` | Full wipe and re-install. **Deletes everything, including the music library at `/var/lib/evo/music`.** The host returns to its pre-evo state. To start over and keep your music, use `reinstall --keep-music` or `wipe-config`. |
| `reinstall --keep-music` | `curl -fsSL <URL> \| sudo bash -s -- --mode=reinstall --keep-music` | Returns the host to vanilla Debian, upgrades it, installs, and puts the music library at `/var/lib/evo/music` back byte-for-byte. Settings, credentials, pairing, household, queue and play history are not kept. |
| `upgrade` | `curl -fsSL <URL> \| sudo bash -s -- --mode=upgrade` | Upgrades an installed player in place. Refuses when Evo is not installed. Updates the operating system packages and replaces the steward, plugins, boot, UI and kiosk with the bundle's. Settings, credentials, pairing, household, queue, play history and the music library stay. |
| `wipe-config` | `curl -fsSL <URL> \| sudo bash -s -- --mode=wipe-config` | Wipes binaries and config only. Keeps the music library untouched. |
| `wipe-user-data` | `curl -fsSL <URL> \| sudo bash -s -- --mode=wipe-user-data` | Vacuums operator-generated state (queues, saved playlists, favourites). |

`reinstall --keep-music` runs these steps, in this order:

1. Fetches and verifies the bundle, runs `apt-get update` and `apt-get upgrade`, and fetches the packaged copy of every modified configuration file of every installed package. The configuration of `sudo`, `openssh-server`, `ifupdown` and `dhcpcd-base`, the boot loader files, `/boot` and the hostname are not reset. Nothing is removed until all of this has succeeded.
2. Stops the service, unmounts everything under `/var/lib/evo`, hashes `/var/lib/evo/music` (the local filesystem; USB and network mounts are not part of it) and moves that directory to `/var/lib/evo-music-aside` by rename. Nothing is copied.
3. Removes `/opt/evo`, `/etc/evo`, `/var/lib/evo`, the Evo service units, sudoers entries and audio configuration, and puts the packaged configuration files back.
4. Installs, as `install` does.
5. Moves the library back and hashes it again. The run fails (exit 5) unless the two hashes are identical.

A bundle that cannot be fetched, verified or shown complete is refused before anything on the host is changed. The command refuses to start when `/var/lib/evo/music` is missing, is a symlink, is a mountpoint, or is on a different filesystem from `/var/lib`. If a run stops while the library is set aside, the library stays at `/var/lib/evo-music-aside/tree` and the message says so; run the same command again to put it back. `--keep-music` is accepted only with `--mode=reinstall`.

`upgrade` runs these steps, in this order:

1. Hashes `/var/lib/evo/music` (the local filesystem; USB and network mounts are not part of it).
2. Fetches and verifies the bundle and shows it complete. A bundle that fails any of this changes nothing.
3. Runs `apt-get update` and `apt-get upgrade`, keeping your changed configuration files, and adds the packages the bundle's plugins need.
4. Stops the service, replaces `/opt/evo` (steward, plugins, catalogue and UI) and the Evo units, and places the configuration, boot and kiosk pieces as `install` does.
5. Starts the service, verifies it, and hashes the library again. The run fails (exit 5) unless the two hashes are identical.

`upgrade` removes nothing under `/var/lib/evo` or `/etc/evo`, does not put packaged configuration files back and does not move the music library. The placement writes the distribution's default plugin configuration files under `/etc/evo/plugins.d` (network, artwork online and multi-room) only when they are absent. A file that is already there is kept, so a multi-room role or a hand edit survives an upgrade. `--multiroom-role` still writes the multi-room file from its flags, and `reinstall` removes `/etc/evo` first and so receives all three defaults. Settings made in the player are kept. `--keep-music` is accepted only with `--mode=reinstall`; `upgrade` refuses it.

Replace `<URL>` with:

```
https://raw.githubusercontent.com/foonerd/evo-device-audio/v0.1.13.10/dist/scripts/evo-install.sh
```

## Troubleshooting

**`curl: command not found`** — your host is missing `curl`. Go back to [Prerequisites](#prerequisites-hard-requirements).

**`sudo: command not found`** — your host is missing `sudo`. Go back to [Prerequisites](#prerequisites-hard-requirements).

**`FAIL: required tool missing: X`** — the installer refused because a base tool is not present. Install with (as root or via sudo):

```bash
sudo apt-get install -y tar gzip openssl coreutils findutils systemd
```

These are part of any working Debian install and should already be there.

**Service will not come up** — capture the last 100 journal lines and share them with the maintainer:

```bash
sudo journalctl -u evo --no-pager | tail -100 > /tmp/evo-install-fail.log
```

**Anything else** — capture the full install output and the journal:

```bash
curl -fsSL https://raw.githubusercontent.com/foonerd/evo-device-audio/v0.1.13.10/dist/scripts/evo-install.sh | sudo bash 2>&1 | tee /tmp/evo-install.log
sudo journalctl -u evo --no-pager > /tmp/evo-journal.log
```

Attach both files to your report.
