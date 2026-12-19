# Changelog

All notable changes to evo-device-audio are recorded here.

## Unreleased

- Software update: the request the updater plugin hands to its root
  wrapper is started with a small fixed environment, a search path and a
  locale, and never with none. Current Debian builds of `sudo` end with a
  crash when they are started with no environment at all, so on a device
  with such a `sudo` a check, an apply or a channel change asked for on the
  glass did nothing and the page said the device refused. Each of them
  reaches the wrapper again.
- Online metadata and artwork: requests to TheAudioDB carry the service's
  current free key. The service retired the earlier free key and answers
  every request made with it "not found", so artist biographies, album notes
  and artist pictures from TheAudioDB did not arrive. Requests are paced
  inside the free key's allowance of 30 a minute: each of the two plugins
  that ask sends at most one request every four seconds.
- Software update: a freshly installed device is no longer offered its
  own install. A check offers a plugin whose installed copy the updater has
  no record of, and an install placed every plugin without a record, so the
  first check on a new device listed each of its plugins as an update. A
  distribution bundle now names the plugin bundles it was composed from in
  `bundle-manifest.toml`, and the installer has the updater record the
  plugins it placed (`evo-apply-update-worker --record-installed`). Plugin
  names in `bundle-manifest.toml` are written as quoted keys; as bare keys
  the document was not valid TOML.
- Online metadata and artwork: a request MusicBrainz could not serve is
  waited out and sent again. MusicBrainz sheds load by answering "busy" and
  naming the seconds to wait; the plugins took that answer as a failure, so
  an artist's details or an album cover did not arrive for that view, and
  three such answers within a minute switched the Cover Art Archive source
  off for five minutes. The wait MusicBrainz names is now kept, up to five
  seconds, and the request is sent again, at most twice, before the answer
  is treated as a failure.
- Software update: the lists a check reads are written whenever a channel
  moves. `scripts/release/write-update-lists.sh` writes and signs, for the
  channel and every triple, the plugin registry and the host-files document
  with its carrier, from the channel pointer file and the source tree at
  the cut's tag. No step of a cut wrote the registry, so it went on listing
  the plugin builds of an earlier cut and a check offered a current device
  older builds; the host-files document was never published, so every check
  reported that the host files could not be checked.
- Online metadata: identical requests made at the same moment share one
  answer. Every screen showing a track asks for its biography, album notes
  and lyrics at once, and each copy of a request made its own calls to the
  outside services, one behind another in the same pacing, so a track's
  information took several times longer to appear than one request needs.
  A request that arrives while the same request is being answered now
  receives that answer.
- DLNA search: a media server that cannot be read while the player is
  still starting is asked again at the next look, twenty seconds later, and
  nothing is reported. The steward answers no request from a plugin until it
  has admitted every plugin, and the first look at the known media servers
  falls inside that time when no fresh copy of a server's content is kept.
  The refusal was written to the journal as a failure and the server was
  left alone for five minutes; the installer's last check reads the journal
  of the fresh start, so an upgrade in place on such a device ended with
  "post-condition verification failed" although everything it installed was
  running. Two minutes after the start a server that cannot be read is
  reported as before.
- Installer: `--mode=reinstall` and `--mode=wipe-config` also remove the
  updater's settings and state (`/etc/evo-updater`, `/var/lib/evo-updater`).
  They were outside the two trees a wipe removed, so a freshly wiped device
  kept the update channel chosen before the wipe and showed the earlier
  install's update history. The placement writes the shipped settings again
  and records the plugins of the fresh install. `--mode=upgrade` and
  `--mode=wipe-user-data` keep both.
- Bluetooth sink: `receiver.bluetooth.seek` (`{ v: 1, position_ms }`) takes
  a phone's player to a position in its track while the phone's own stream
  is the one being played. The sink presses the phone's fast forward when the
  position is ahead of where the phone says it is and its rewind when it is
  behind, holds the key until the phone reports the position or one past it,
  and then lets go. A hold that does not move the position is pressed again
  each second, for phones that step once per press, and no hold lasts longer
  than a minute. A new seek lets go of the one in progress before it starts,
  and turning the receiver off lets go of the key; the phone is not left
  seeking. A phone that does not take the key is an error, not a success. A
  position the phone does not report, one past the end of the track, and a
  phone with no player are refused and press nothing. The position the phone
  reports while the key is held reaches the player as it always has. The
  verb carries no scope, like the player's other transport verbs.
  `receiver.bluetooth.control` still names a key and never a position.
- Network: the operator's raise of the hotspot on a radio that can be a
  station and an access point no longer ends in "refusing to raise the
  hotspot on a station interface" when the access point's own interface has
  been claimed as a station since it was made. The raise now sets that
  interface to access point mode once, as the start-up raise does, and
  raises the saved hotspot on it. An interface that cannot be set is one
  error that says the access point interface could not be set; nothing is
  activated and nothing is tried again. An interface that already reads as an
  access point is not touched, a hotspot sharing the station's interface is
  not set, and the hotspot is never moved onto the station radio.
- Metadata (online): when the file named by `lastfm.api_key_path` cannot be
  read, the plugin now logs that the file could not be read and is not used.
  The line used to say the provider stays disabled, which was untrue: a Last.fm
  key stored in the credential vault or set inline as `lastfm.api_key` still
  gives the provider a client. Behaviour is unchanged: an unreadable file
  contributes no key, a readable one is used, and an inline key overrides it.
- Artwork (online): a stored fanart.tv value that is not text now logs that
  the value is not text and that the fanart.tv client is cleared. The line
  used to say the fanart.tv source stays disabled, which was untrue when a
  client was already installed. Behaviour is unchanged: a value that is not
  text still clears the client, and a vault that cannot be read still leaves
  it as it was.
- Metadata (online): a Last.fm key that cannot be read when the plugin
  loads no longer causes the old config-file key to be stored over it. A
  failed read says nothing about the key, so it now produces no Last.fm
  client and stores nothing; the same holds for a row that is blank or not
  text. A load that finds no row still moves a config-file key into the
  vault, and a row with a value is used as it is.
- Metadata (online): a Last.fm, Discogs or Genius key removed from the
  credential screen takes effect without a restart. The credential screen
  removes a credential by its hash, so the change names no key, and the
  plugin only acted on a change that named one, which left the removed key's
  client in place until a reload. A removal that names no key now reads the
  three keys from the vault again: a key that is absent, empty or not text
  clears its client, a key with a value gets a client, and a key that
  cannot be read at that moment leaves its client as it was. A key that is
  still stored is not cleared, and the on or off the operator chose for a
  provider is kept. A removal that names a key still affects only that key.
  A key stored or replaced is read the same way: a key that cannot be read
  at that moment leaves its client as it was, where before it was taken for
  an absent key and the client was cleared. No verb or schema changes.

- Artwork (online): the Discogs token is read again on each artist-artwork
  resolve. The token is the operator's Discogs Personal Access Token, owned
  by the metadata plugin, and was read once when the plugin loaded, so a
  token stored, replaced or removed afterwards was not seen until a reload.
  Each artist-artwork resolve now reads it through the framework's
  provider-credential grant and uses it for that resolve alone: a token with
  a value is used; an absent, empty or non-text token means Discogs is not
  called for that resolve; and a read that fails skips Discogs for that
  resolve only, so the next one reads again. Nothing is kept from one
  resolve to the next. One rate limit on Discogs requests, made at load, is
  shared by every resolve. The cascade order, the provider list and the
  metadata plugin's own Discogs client are unchanged, and no verb or schema
  changes.

- Artwork (online): a changed fanart.tv key takes effect without a restart.
  The fanart.tv client is built from `fanart_tv_personal_api_key` when the
  plugin loads, and until now stayed as it was built when that key was
  stored, replaced or removed. The plugin now follows the credential vault:
  a key with a value installs a client built from it, replacing the one
  before; an empty or removed key clears the client, so the source is
  skipped, including a key removed from the credential screen, which names
  no key and is settled by reading the vault again; a change to any other key leaves the client alone; and a vault
  that cannot be read at that moment leaves the client as it is. The rate
  limit on fanart.tv requests carries over across a change. The Discogs
  client, the cascade order and the provider list are unchanged, and no verb
  or schema changes.

- Network: the saved hotspot comes back after a restart even when the
  access-point interface has been turned back into a station. Holding the
  interface off NetworkManager makes the supplicant let go of it, and the
  interface can read `managed` after the load has already set it to AP; the
  raise then declined and the hotspot stayed down until the next restart.
  When the load finds the interface is not an access point it now holds it
  off NetworkManager again, sets it to AP once, and reads it again: read as
  AP, the hotspot is raised once; read as anything else, the load stops with
  the hotspot down and does not try again. The hotspot is never raised on an
  interface that is not an access point, the saved profile is not moved onto
  the station radio, and nothing is raised or repaired while flight mode is
  on. No verb or schema changes.

- Network: a Wi-Fi radio that appears or disappears re-applies the saved
  network intent once. The supervisor looks at the host's Wi-Fi netdevs after
  each probe cycle; when one has appeared or gone, the saved intent goes
  through role assignment again, so a second radio plugged in after boot is
  put to work and a radio that leaves is dropped from the roles. A pinned
  station name (`wifi.ifname`) and a pinned access-point name
  (`fallback.hotspot_ifname`) stay where the operator put them. The
  plugin's own access-point interface and anything an apply itself makes are
  not counted as a change. Nothing is re-applied when no intent was saved or
  when `iw` cannot say what the host has. While flight mode is on nothing is
  applied and NetworkManager is not asked for anything, but the change is
  held rather than forgotten: the first look after flight ends applies the
  saved intent once. A re-apply that does not succeed is not retried until
  the next change.
  Also fixed: with only the access point pinned, the station could be ranked
  onto the pinned radio when a better second radio appeared beside it; the
  station is now chosen from the other radios whenever there is one. No verb
  or schema changes.

- Player 0.1.8: another track ends the position held for a capture. A sender
  tells the player how far into its track it is and how long the track is;
  the player believed that for fifteen seconds after the last time it was
  said, so a capture that moved on to another track showed the last track's
  length until then. When the title a sender names for a capture differs from
  the one the capture has, the held position and length are dropped at once.
  A position stated after the new title is that track's. The first title
  keeps a position stated before it, and the same title said again, or a
  statement that names no title, is not another track. No verb or schema
  changes.

- AirPlay receiver 0.3.3: another track ends the last track's position. When
  a sender names a different title from the one it named before, the position
  and length stated for the last track are dropped, in the state shown (the
  `remote` object's length and position) and in what the receiver keeps
  telling the player; before, the receiver went on restating them for the new
  title until the sender named a new position. A position that arrives after
  the new title is that track's. The first title keeps a position named before
  it, and the same title said again, with another cover or album, or a
  statement that names no title, is not another track. The position the
  library works out from the audio follows the same rule: the track extent
  the sender gave is dropped when a different title is named, so the old
  length is not reported again as the audio plays. For a later track the
  sender names the title first and then its extent (`progress:`); an extent
  that arrives after the new title is that track's. A stream that ends or is
  replaced takes the title with it, so the next stream's first title keeps the
  extent named before it. The `airplay_sender` example gains `--next` for a
  realtime stream.

- AirPlay receiver 0.3.2: the length of a track is no longer lost when the
  stream starts. A sender says where its track starts and ends (`progress:`)
  and then sets the stream up; the receiver kept that extent, and then
  dropped it as the stream began, so the position was reported with no length
  (a realtime stream from Spotify showed `0:52/0:00`). The extent that arrived
  for a stream is now kept, and the length is reported as the audio plays. The
  extent a stream had is still dropped when it ends, and when a new stream is
  set up over one that is still running, so a track never inherits the last
  one's length; a stream whose sender names no extent has no length. The
  `airplay_sender` example sends `--progress` before a realtime stream is set
  up.

- AirPlay receiver 0.3.1: a plain RTSP `FLUSH` on a realtime stream is
  answered `200 OK` instead of `501 Not Implemented`. It discards the audio
  already queued for the stream that comes before the RTP timestamp the
  request names (`RTP-Info: seq=…;rtptime=…`: everything up to, but not
  including, that packet), or all of it when the request names none or names
  `0`; packets that arrive afterwards play, and the stream stays up. It is
  not a pause and reads no position. A `FLUSH` with no stream, or on a
  buffered stream, is answered as before. The `airplay_sender` example gains
  `--flush` for a realtime stream.

- AirPlay receiver 0.3.0: realtime audio is played, so an app that sends its
  audio as a realtime stream (Spotify on an iPhone or iPad, for one) can be
  AirPlayed to the receiver. A realtime stream is accepted in one format only:
  Apple Lossless at 44.1 kHz, 16-bit, stereo, 352 frames to a packet
  (`audioFormat` `0x40000`, `spf` 352, a 32-byte key); the receiver opens
  each UDP datagram with the stream key, decodes it and plays it in the order
  it arrives, with no clock of its own. A datagram that does not open or does
  not decode is dropped, one that arrives while the player is two seconds
  behind is shed, and the count is reported when the stream ends. A stream of
  any other type or format is refused with `400 Bad Request` as before, and
  the log line for the refusal names what it asked for. Buffered audio
  (Apple Music) is unchanged. New dependency feature: `symphonia`'s `alac`
  codec. The `airplay_sender` example gains `--realtime`.

- AirPlay receiver 0.2.3: when a sender asks for a stream the receiver does not
  play (anything but buffered audio, such as the realtime audio some apps
  send), the refusal is unchanged (`400 Bad Request`) and the log line now also
  names the audio format and the frame size the sender asked for, and the
  length of the key it sent. The key itself and the request are not logged.

- AirPlay receiver 0.2.2: the device id the receiver advertises (`deviceid`, and
  the name prefix of its `_raop._tcp` service) no longer depends on which
  network interfaces are up when the receiver starts. It was the address of the
  first interface by name that was up, so a host whose access point's virtual
  interface (`ap0`, a locally administered address) was up advertised that
  address, and the network card's own after the access point had not yet come
  up. A universally administered address (a network card's own) is now
  preferred over a locally administered one, then an interface that is up, then
  the first by name; with only locally administered addresses the choice is as
  it was. A host that advertised an access point's address advertises its
  network card's from this version on, once: senders see it as the same device
  with a new identifier.

- AirPlay receiver 0.2.1: a sender that reaches the receiver by its IPv6
  link-local address (`fe80::/10`, which is how an Apple device on a home
  network commonly does) can now set a stream up. The receiver took the
  address the control connection arrived on but not the interface it arrived
  on, so binding the session's event, control and audio sockets on it was
  refused by the kernel ("Invalid argument") and the sender was answered
  `503 Service Unavailable` at its first `SETUP`. Every socket of the session
  is now bound on that address and interface. The address told to the sender
  for its event channel is unchanged. The remote control of such a sender is
  asked for on its interface and is called only on the same address on the same
  interface; the same address on another link, or a link-local address whose
  interface is not known, is refused as another host. `evo-airplay`:
  `Event::SessionStarted` gains `peer_scope` (the interface of a link-local
  `peer`, `0` otherwise), and the synthetic sender's data channel connects on
  the receiver's interface.

- AirPlay receiver 0.2.0 and player 0.1.7: the Apple device is operated from the
  player. The receiver notes the sender's remote control from its requests
  (`DACP-ID` and `Active-Remote`, checked: hexadecimal and decimal digits only)
  and, over the system message bus and the local mDNS daemon, finds the
  sender's `iTunes_Ctrl_<DACP-ID>._dacp._tcp` service; it will call it only on
  the address the sender's stream came from. New verbs: `receiver.airplay.control`
  (`{ v: 1, action }`, one of `play`, `pause`, `stop`, `next`, `previous`) and
  `receiver.airplay.seek` (`{ v: 1, position_ms }`, absolute, the sender's
  `dacp.playingtime`). The state envelope gains an optional `remote` object
  (`device`, `player` with `status`, `track`, `position_ms`, `controllable`,
  `browsable`), the shape of the Bluetooth sink's. The sender's playback
  position and track length reach the player as `set_capture_progress`
  (restated at every check, so a pause does not let it go stale), and the cover
  the sender supplies (JPEG or PNG, up to 2 MiB) is put in the framework's
  asset cache and named to the player, which shows it as the current capture's
  artwork (`set_capture_tags` gains an optional `artwork_hash`; the artwork
  URL of a capture with a cover is `/api/v1/audio/artwork/<hash>`). The
  receiver now declares outbound network, for the sender's remote control
  only. Not in this change: the sender's play queue (its response format has
  not been read from a device).
- Bluetooth sink 0.4.0 and player 0.1.6: a capable phone is operated from the
  player. The player has a new verb, `set_capture_progress` (`{ v: 1, capture,
  elapsed_ms, duration_ms }`): while that capture is the current song,
  `get_now_playing` and the now_playing subject carry those two numbers as
  `elapsed_ms` and `duration_ms` in place of the time MPD has had the stream
  open. The player still refuses to seek a live capture. The Bluetooth sink
  tells the player how far into its track the phone is (from the phone's own
  position and track length, every couple of seconds while it plays) and
  gains: `receiver.bluetooth.control` actions `fast_forward`, `rewind` and
  `release` (the phone seeks until released; there is no way to name a
  position); `receiver.bluetooth.set_volume` (`{ v: 1, percent }`, the player's
  volume sent to the phone); `receiver.bluetooth.list_items`, `open_folder`
  and `play_item` for a phone that lets its player be browsed (`remote.player
  .browsable`), which list nothing for a phone that does not. Only an entry a
  listing handed out can be opened or played.
- Bluetooth sink 0.3.0: the phone's own controls (AVRCP) are carried across.
  The sink reads what the host stack exposes of a connected phone: its volume
  (the stack's 0 to 127 scale), and its media player (status, position and the
  track's title, artist, album, duration and numbers). While the phone's stream
  is the one being played, a change of the phone's volume sets the player's
  volume (the volume a stream starts with is not applied, only changes after it),
  and the track the phone names becomes what the capture shows (title, artist,
  album; the device's own tags while the phone names no title). The state
  envelope gains an optional `remote` object (`device`, `volume_percent`,
  `player`), absent while no connected phone says anything. A new verb,
  `receiver.bluetooth.control` (`{ v: 1, action }`, action one of `play`,
  `pause`, `stop`, `next`, `previous`), sends the command to the phone's player;
  it is refused when no connected phone has a player and is retryable when the
  phone or the stack does not take it. Cover art is not carried: the host stack
  fetches it only through its separate OBEX daemon, which this device does not
  run.
- Backup plugin 0.1.5: the package carries the import refusal text of the
  previous change (`backup version 2 unsupported; expected 1`). Crate and both
  manifests move together.
- Backup import: a backup of another version is refused with
  `backup version 2 unsupported; expected 1`, and one with no whole-number
  version with `backup version missing; expected 1`. The text used to carry the
  debug form of an option (`Some(2)`). Only the reason string changes; the
  refusal, its class (permanent) and the point it is raised (before any owner is
  called) are as before. A test pins the three texts.
- Bluetooth sink: the link transport reads the stack's packet socket through a
  tokio `UnixStream` (the descriptor is taken as an owned one and wrapped; reads
  are `readable` plus `try_read`, the same `read` on the same socket) instead of
  `AsyncFd`. Every tokio release patched against RUSTSEC-2026-0386 deprecates
  `AsyncFd::new` and offers only an `unsafe` replacement, which this workspace
  forbids, so tokio moves from 1.53.1 to 1.54.1 with this change. Tests drive
  the transport over a datagram pair (packet boundaries and order kept, a read
  waits for the reactor and wakes on a packet) and a stream pair (a closed or
  shut-down link ends the stream cleanly). `org.evoframework.receiver.bluetooth`
  is 0.2.1.
- Dependency lock: the workspace follows the framework's advisory-clearing lock
  (the sibling `evo-core-eng` checkout at `74eddf3`): h2 0.4.21, quinn 0.11.12
  and quinn-proto 0.11.19, quinn-udp 0.5.16, rustls 0.23.46 with aws-lc-rs
  1.19.0, aws-lc-sys 0.47.0, rustls-webpki 0.103.17, webpki-roots and
  webpki-root-certs 1.0.12, url 2.5.9 with form_urlencoded 1.2.3, anyhow
  1.0.105 and rustix 1.1.6, and `lru` moves from 0.12.5 to 0.18.5 (the
  artwork cache; RUSTSEC-2026-0253 is patched from 0.18.2). tokio follows in
  the Bluetooth entry below.
- Privileges records, second pass: the capability-intent texts on `network`,
  `network.shares`, `network.smb-server` and `storage.usb` now say what the code
  returns. Several named `PluginError::Permanent` where the code returns
  `Transient` (mount helpers, `testparm`, the smbd restart, the user-sync
  wrapper), and several promised shelf states, events and operator remedy
  strings that nothing sets. The wrapper refusals on `storage.usb` stay
  `Permanent`. The same pass covers `alarm`, `identity.locale`,
  `playback.options`, `source.dlna`, `system.kiosk` and `system.power`: for
  example `system.power` said every reboot call answers `Transient` (a call
  that succeeds answers Ok), `identity.locale` said a zone set with no shelf
  dispatcher is `Transient` (it is `Permanent`), and `playback.options` said
  the plugin admits and answers defaults when its state cannot be read (a
  state file that cannot be read fails the load). A unit test in each of the
  ten plugins calls the plugin's own error mapping, or runs the failing call,
  and fails when the record names a class the code does not return.
- Unused declarations removed. The network plugin never runs `rfkill` (radio
  block state is read from `/sys/class/rfkill`, the radio is switched through
  `nmcli`), and nothing runs `blockdev` (volume size comes from `lsblk`). The
  `rfkill_invocation` intent, the `rfkill` and `blockdev` required binaries, the
  `rfkill` sudoers grant, the plugin's unused `rfkill` dispatcher, probe entry
  and its two config keys (`rfkill_path`, `rfkill_timeout_ms`, which were read
  and never used) are gone, and the network and USB documents no longer say the
  plugin runs them. A host with no `rfkill` or `blockdev` is no longer refused.
  `privileges-admission-honesty.test.sh` fails if either declaration or grant
  returns.
- Ed25519: the workspace signs and verifies with `ed25519-dalek` 3, and
  `Cargo.lock` resolves `curve25519-dalek` 5.1.0 (was 4.1.3, which
  RUSTSEC-2026-0620 names: on its AVX-512 backend scalar multiplication with an
  attacker-chosen point can return a wrong result). The framework crates the
  workspace links must sit on the same stack, or two would share one lock, so
  until a published framework tag carries it the workspace builds against the
  sibling `evo-core-eng` checkout through a `[patch]` table (at the
  ed25519-dalek 3 commit and the one after it); the table is deleted when a tag
  is pinned. `evo-airplay` makes its identity key from 32 bytes of the system
  random source, as `SigningKey::generate` is no longer available over that
  generator. `ed25519-lock.test.sh` fails if an older curve25519-dalek or
  ed25519-dalek returns to the lock or a framework crate is linked from two
  sources; the updater's trust test now also runs RFC 8032 test 2 through the
  PEM path.
- Privileges records: the `failure_mode` of 19 required binaries on `network`,
  `network.shares`, `network.smb-server` and `storage.usb` said the plugin would
  warn at admission and run degraded under reason codes (`smbclient_missing`,
  `findmnt_missing` and fourteen more) that exist nowhere else. The parity gate
  refuses to admit a plugin whose declared binary is absent, whatever the text
  says, and none of the four plugins sets a degraded state. Each text now says
  it is refused, then what the plugin does if the program goes missing after
  admission, read from the code: for example the storage wrapper has no
  fallback for a missing `findmnt` and the `blockdev` size fallback never
  existed. The three headers and the `lsblk` capability text say the same.
  `privileges-admission-honesty.test.sh` fails when a record again promises a
  warning, a degraded or Unhealthy state or a reason code at admission.
- Redeploy: the readiness line at the end of `dist/scripts/deploy-distribution.sh`
  no longer warns on a healthy steward. It counted info-level lines ("evo
  ready", "fast path listening") in the last 30 seconds of the journal, and a
  steward at its default warn level writes none, so every deploy warned. It
  now reads the steward's own client socket in the table of listening sockets
  (waiting up to 30 seconds for it to bind) and still accepts the lines where
  the steward writes them; only an active steward that shows neither warns.
  The journal is read from this start of the steward. The decision is in
  `dist/scripts/lib/steward-ready-verdict.sh`, driven by
  `deploy-ready-check.test.sh`.
- Redeploy: `dist/scripts/deploy-distribution.sh` runs the installer's package
  step on the target before it builds or stops anything, so a missing host
  package is installed or the deploy stops naming it. It enabled the units the
  plugins declare and installed no package, so a box that lacked one had a
  plugin refused at admission after the steward had restarted. The functions it
  ships are the installer's own, taken from `evo-install.sh` as they stand; the
  units-only loop is gone. `deploy-package-step.test.sh` runs the step against
  stand-ins for ssh, apt and systemctl.
- In-app updater: an apply of a plugin is refused as `host_package_missing`
  when the new bundle's privileges record names a program the device does not
  have, before anything is changed. The refusal names the program and its
  package; the installed bundle, its state and the rollback copies are
  untouched, and the steward is not restarted. Before, such a bundle was
  swapped in, refused at admission and rolled back. The updater installs no
  package; the installer brings it. The helper's program-to-package table is
  held equal to the installer's by `install-deps-no-mines.test.sh`.
- AirPlay receiver: a stream refused because the player is playing another
  capture (the Bluetooth sink's) is shown as `degraded` with reason
  `capture_busy`, for a minute, instead of `playback_refused` that cleared
  itself after about fifteen seconds. The receiver now recognises the player's
  refusal words (`capture_busy`, `capture_idle`, `capture_absent`) as a real
  device delivers them, whatever class the message arrives under, so an
  operator's stop of the capture ends the stream at once rather than after
  the player has "not answered" a few times.
  `org.evoframework.receiver.airplay` is 0.1.4.
- Ship list: the Bluetooth sink (`org.evoframework.receiver.bluetooth`) is on
  `dist/scripts/lib/oop-plugins.sh`, so the installer bundle, the redeploy
  script and the published pieces carry it, and the installer brings the
  `bluez` package it declares. The list is 27 plugins and none is staged. The
  sink is off until the operator enables it.
- Installer: every host program a plugin runs, and every host daemon it
  talks to over the system bus, is declared in that plugin's privileges
  record, and the installer brings the package that provides it. Before, the
  installer stopped at its package step for `identity.locale` (`timedatectl`
  had no package mapping); the Bluetooth sink and the AirPlay receiver
  declared nothing although they need BlueZ and Avahi; and several plugins
  ran `sudo`, `systemctl`, `fuser`, `mpc`, `showmount`, `hostnamectl` and the
  systemd mount tools without declaring them (a minimal host had no
  `psmisc`, so a busy drive or share was refused without naming what held
  it). New mappings: `timedatectl`, `hostnamectl`, `journalctl`,
  `systemd-run`, `systemd-mount`, `systemd-umount` (systemd), `fuser`
  (psmisc), `showmount` (nfs-common), `visudo` (sudo), `bluetoothctl`
  (bluez). `install-deps-no-mines.test.sh` fails when a plugin runs or talks
  to something it does not declare, when a declared binary has no mapping,
  or when the installer's package step does not finish on a host with none of
  the packages. The installer's own tools are no longer a hand-installed
  precondition: a host without `openssl` or `curl` is given them before
  anything on the device is touched, and `procps` and `kmod` come with the
  baseline. `docs/INSTALL-DEPS-NO-MINES.md` lists what is brought.
- Playback: the player takes a second live source, the Bluetooth sink's, beside
  the AirPlay receiver's, and plays one at a time: a stream is refused while
  another is being written, and the refused side keeps its stream unacquired.
  `org.evoframework.playback.mpd` is 0.1.5.
- Stored playlists: a playlist's view lists a network stream by the title,
  artist, album and composer the player last knew it by, where the server
  gave the playlist none (MPD reads no tag from an HTTP stream, so a saved
  playlist of DLNA tracks showed bare addresses). Only fields MPD left empty
  are filled; a library row is listed as MPD gives it, and a stream the
  player has never seen is still listed without a title.
  `org.evoframework.playback.mpd` is 0.1.4.
- Backup restore: the mixer (`mixer_type`, `mixer_device`, `mixer_control`)
  goes back whole or not at all. A hardware mixer is put back only if the
  device has that control on that card (read through `delivery.list_mixers`);
  otherwise the device keeps its own mixer and the restore reports one
  item, `mixer`, naming it. A backup taken on one device no longer points
  another device's volume control at a mixer it does not have.
- Ship list: the DLNA renderer and the AirPlay receiver
  (`org.evoframework.receiver.dlna`, `org.evoframework.receiver.airplay`)
  are on `dist/scripts/lib/oop-plugins.sh`, the one list the installer
  bundle, the redeploy script and the published pieces are built from. A
  redeploy no longer removes them, and `oop-list-parity.test.sh` fails when
  a plugin in the tree is missing from the list.
- In-app updater: the `org.evoframework.system.updater` plugin and a root
  helper (`evo-apply-update`) that checks a signed registry, applies one
  plugin at a time with the previous bundle kept and a restore if the new
  one is not admitted, delivers the host wrappers and sudoers grants, and
  writes the installed release record. See `dist/UPDATER.md`.

## [0.1.13] - 2026-09-01

First public release of the evo-device-audio plugin commons for
the audio domain: brand-neutral plugins signed by the evo project,
consumed by any audio distribution that admits them.

- Full plugin population for the audio domain (playback, metadata,
  artwork, ALSA composition + delivery, network shares, USB
  storage, kiosk system integration, notifications, power).
- Signed by the commons plugin key; verifier public half shipped
  at keys/commons-plugin-signing-public.pem.
- Cross-architecture bundles (x86_64-unknown-linux-gnu,
  aarch64-unknown-linux-gnu) published to
  foonerd/evo-device-audio-artefacts as v0.1.13 GH Release.
