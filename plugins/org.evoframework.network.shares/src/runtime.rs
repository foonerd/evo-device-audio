// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0

//! NAS / SMB / NFS share management primitive.
//!
//! The framework-tier substrate the operator sees as "point evo
//! at music wherever the music lives — local disk, NAS over SMB,
//! NAS over NFS, or files uploaded directly to the device —
//! without ever editing a shell file by hand." This module owns
//! the durable share-record model, TOML persistence at
//! `<state_dir>/network_shares.toml`, and the value types the
//! runtime primitive (landing in follow-on commits) consumes.
//!
//! ## Types
//!
//! [`ShareRecord`] captures one operator-configured share:
//! filesystem type ([`FsType::Cifs`] or [`FsType::Nfs`]), host,
//! remote path, credential shape ([`Credentials`]), operator-
//! supplied mount options, and the persisted mount metadata
//! ([`persisted_vers`](ShareRecord::persisted_vers),
//! [`mount_root`](ShareRecord::mount_root),
//! [`last_mounted_at_ms`](ShareRecord::last_mounted_at_ms)) the
//! runtime writes back after successful operations.
//!
//! ## Passwords never on disk
//!
//! [`Credentials::UserPassword`] carries a
//! [`credential_key`](Credentials::UserPassword::credential_key)
//! — a string handle into the framework's credential vault
//! (`crate::credentials`) scoped to the network-shares
//! plugin-id. The password bytes never appear in
//! [`ShareRecord`] and never round-trip through the TOML file.
//!
//! ## Persistence shape
//!
//! [`NetworkSharesState`] is the on-disk root: a version marker
//! plus the ordered list of [`ShareRecord`]s. Ordering is
//! creation order (operator-visible in the UI list). Every
//! mutation runs through [`NetworkSharesState::save`] which
//! writes atomically (temp file + rename) so a mid-write crash
//! never leaves a truncated shares file that would fail to
//! parse at next boot.

use async_trait::async_trait;
use evo_plugin_sdk::contract::{
    ExternalAddressing, SubjectAnnouncement, SubjectAnnouncer,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;
use tokio::sync::Mutex;

/// On-disk persistence schema version. Bumps land alongside a
/// migration path in [`NetworkSharesState::load`].
pub const NETWORK_SHARES_SCHEMA_VERSION: u32 = 1;

/// CIFS dialect probe ladder. Lifted verbatim from the
/// volumio-evo reference implementation. Ordered lowest-first;
/// the mount runtime iterates and persists the first success.
/// SMB1/NT1 is NEVER included by design — operators who need
/// SMB1 must explicitly set `vers=1.0` or `vers=NT1` in
/// [`ShareRecord::advanced_options`].
///
/// Order is preserved from the volumio-evo reference (years of
/// production experience). Any change to the direction of this
/// ladder MUST be gated on rig-level performance data across
/// the target NAS matrix and explicit user authorization — the
/// volumio-evo choice is not a "wrong default"; it is a proven
/// default whose reasoning includes performance characteristics
/// that a modern-first ladder can regress.
pub const CIFS_VERS_PROBE_LADDER: &[&str] =
    &["2.0", "2.1", "3.0", "3.02", "3.1.1"];

/// Probe that answers whether a share host is listening on a
/// port. Injected so a unit suite never opens a socket.
pub type HostReachableProbe = Arc<dyn Fn(&str, u16) -> bool + Send + Sync>;

/// Probe that names what is holding a mount point, as
/// `"<pid>:<comm>"` entries. Production shells out to `fuser`;
/// injected so a unit suite never does, and so the refusal path
/// can be proven end to end without a busy mount to hand.
///
/// Blocking on purpose: it forks a process and reads `/proc`,
/// and the caller runs it on a blocking thread — the same
/// posture as the `mpc` work in this file.
pub type HolderProbe = Arc<dyn Fn(&Path) -> Vec<String> + Send + Sync>;

/// Production host-reachability probe: a short-timeout TCP
/// connect to the share host's service port.
///
/// Deliberately a connect and nothing more. It answers "is
/// something listening", which is the question that decides
/// whether a mount attempt is worth making; it does not
/// negotiate, authenticate, or infer anything about the share.
pub fn default_host_reachable(host: &str, port: u16) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let timeout = std::time::Duration::from_millis(1500);
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

/// The port a share host must answer on before this runtime will
/// spend a mount attempt on it.
///
/// Carrier is not reachability. A device can hold a link, an
/// address and a default route while the NAS is off, still
/// booting, or on a subnet the device cannot route to. The boot
/// gate answers "has this device got a network"; this answers
/// "is the server there", and only the second one justifies
/// walking a dialect ladder.
///
/// Total over [`FsType`] rather than over a string: a new
/// filesystem type is a compile error here, so whoever adds one
/// chooses its port instead of inheriting SMB's by default.
pub fn probe_port_for_fstype(fstype: FsType) -> u16 {
    match fstype {
        FsType::Cifs => 445,
        FsType::Nfs => 2049,
    }
}

/// The path under `<state_dir>/` this module owns.
pub const NETWORK_SHARES_FILE: &str = "network_shares.toml";

/// The mount-point root under which per-share mount points are
/// created. Lives under the framework's `/var/lib/evo/music/`
/// data-plane convention (INTERNAL / USB / NAS) so operators
/// browsing the music library see a single unified tree. The
/// distribution installer creates the root at first-boot per the
/// four-primitive install/reset contract; this crate never
/// creates the directory itself and never falls back to any
/// other location.
pub const NAS_MOUNT_ROOT: &str = "/var/lib/evo/music/NAS";

/// Stable per-share identifier. UUIDv4 rendered as canonical
/// lowercase hex-with-hyphens. Survives operator renames of
/// the [`ShareRecord::alias`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShareId(pub String);

impl ShareId {
    /// Mint a fresh identifier for a new share record.
    pub fn new_v4() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }
}

impl std::fmt::Display for ShareId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The filesystem type the share uses. Determines the mount
/// helper (`mount.cifs` vs `mount.nfs`) and the probe/negotiation
/// policy the runtime applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsType {
    /// CIFS/SMB — the runtime applies the dialect probe ladder
    /// per [`CIFS_VERS_PROBE_LADDER`] unless
    /// [`ShareRecord::advanced_options`] carries an explicit
    /// `vers=` value.
    Cifs,
    /// NFS — kernel auto-negotiates the version (v4 → v3 → v2).
    /// The runtime surfaces the negotiated version from
    /// `/proc/mounts` after successful mount.
    Nfs,
}

impl FsType {
    /// The systemd/mount `-t` type string.
    pub fn as_mount_type(self) -> &'static str {
        match self {
            FsType::Cifs => "cifs",
            FsType::Nfs => "nfs",
        }
    }
}

/// How the runtime authenticates to the share.
///
/// Guest and key-file forms carry all their material inline in
/// the record. [`Credentials::UserPassword`] carries only the
/// username and a
/// [`credential_key`](Credentials::UserPassword::credential_key)
/// handle; the password bytes live in the framework credential
/// vault (`crate::credentials`) under the shares primitive's
/// plugin-id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Credentials {
    /// Guest access (SMB anonymous / NFS with no user mapping).
    Guest,
    /// Username plus password. The password is stored in the
    /// framework credential vault under `credential_key`; the
    /// vault's per-plugin scoping isolates share credentials from
    /// every other credential consumer. `domain` carries the AD /
    /// workgroup name when the target NAS requires one; empty /
    /// absent means "no explicit domain — mount.cifs infers".
    UserPassword {
        /// The username portion of the credential — written into
        /// the mount credentials file's `username=` line, never
        /// on argv.
        username: String,
        /// Handle into the framework credential vault where the
        /// password bytes live. Scoped by the shares primitive's
        /// plugin-id at the vault boundary. The password itself
        /// is written into the mount credentials file's
        /// `password=` line, never on argv.
        credential_key: String,
        /// Optional AD workgroup / domain name. Required when the
        /// target NAS is domain-joined (any Synology in AD mode,
        /// most Windows Server shares); left absent for
        /// standalone SMB servers. Written into the mount
        /// credentials file's `domain=` line when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        domain: Option<String>,
    },
    /// Key-file credential (NFS-style keytab; operator-managed).
    /// Framework does not manage the file's lifecycle — the
    /// operator places it, the runtime references its path.
    KeyFile {
        /// Absolute path to the operator-managed key file. The
        /// runtime never reads or writes the file itself.
        path: PathBuf,
    },
}

/// The immediate operational state of a configured share.
/// Surfaced on the per-share reactive subject the runtime
/// publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountState {
    /// Not currently mounted. Boot has not yet reached this
    /// share, or the operator has unmounted it, or a prior mount
    /// attempt bailed transient.
    Unmounted,
    /// Mount attempt in flight. For CIFS this includes the probe
    /// ladder — the runtime updates [`MountState::Mounting`] with
    /// the current probe dialect for operator visibility.
    Mounting,
    /// Mount succeeded and the mount point is active.
    Mounted,
    /// Mount attempt failed with a non-transient reason. Operator
    /// action (edit share, retry, remove) is required.
    Failed,
}

/// Configured-share record. Persisted in
/// `<state_dir>/network_shares.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareRecord {
    /// Stable UUIDv4 identifier.
    pub share_id: ShareId,
    /// Operator-set display name. May be edited without changing
    /// [`ShareRecord::share_id`].
    pub alias: String,
    /// CIFS or NFS.
    pub fstype: FsType,
    /// Host IP or DNS name.
    pub host: String,
    /// Remote share path (CIFS share name or NFS export path).
    pub path: String,
    /// Authentication shape.
    pub credentials: Credentials,
    /// Operator-supplied mount-options string, verbatim.
    /// Framework composes final options as
    /// `<framework-defaults>,<advanced_options>`.
    #[serde(default)]
    pub advanced_options: String,
    /// The dialect the runtime successfully negotiated on the
    /// most recent CIFS mount. Written after first success;
    /// cleared on failure of the persisted dialect (e.g., NAS
    /// firmware upgrade dropped SMB2.0 support) so the next
    /// mount re-runs the ladder. Always `None` for NFS.
    #[serde(default)]
    pub persisted_vers: Option<String>,
    /// Local mount-point path. Defaults to
    /// `/var/lib/evo/music/NAS/<sanitized_alias>` at record-creation time.
    pub mount_root: PathBuf,
    /// Wall-clock millis when this record was first created.
    /// Used by operator UI for "added `<n>` ago" freshness.
    pub created_at_ms: i64,
    /// Wall-clock millis of the last successful mount. `None`
    /// means the share has never been successfully mounted.
    #[serde(default)]
    pub last_mounted_at_ms: Option<i64>,
}

impl ShareRecord {
    /// Return the default mount root for a fresh share record
    /// keyed on the operator alias. Sanitisation collapses
    /// characters that are illegal in filesystem path segments
    /// so the operator's chosen alias never produces an invalid
    /// mount point.
    pub fn default_mount_root(alias: &str) -> PathBuf {
        let sanitized: String = alias
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed = sanitized.trim_matches('_').to_string();
        let name = if trimmed.is_empty() {
            "share"
        } else {
            &trimmed
        };
        PathBuf::from(NAS_MOUNT_ROOT).join(name)
    }

    /// Mint a fresh record from operator-supplied fields.
    /// Auto-populates [`ShareRecord::share_id`] via
    /// [`ShareId::new_v4`], [`ShareRecord::mount_root`] via
    /// [`ShareRecord::default_mount_root`], and
    /// [`ShareRecord::created_at_ms`] to the supplied timestamp
    /// (caller passes it to keep the module clock-source-agnostic
    /// per the framework's Time and Clock Trust contract).
    /// [`ShareRecord::persisted_vers`] +
    /// [`ShareRecord::last_mounted_at_ms`] start as `None`.
    pub fn new(
        alias: String,
        fstype: FsType,
        host: String,
        path: String,
        credentials: Credentials,
        advanced_options: String,
        created_at_ms: i64,
    ) -> Self {
        let mount_root = Self::default_mount_root(&alias);
        Self {
            share_id: ShareId::new_v4(),
            alias,
            fstype,
            host,
            path,
            credentials,
            advanced_options,
            persisted_vers: None,
            mount_root,
            created_at_ms,
            last_mounted_at_ms: None,
        }
    }
}

/// Operator-supplied partial update for
/// [`NetworkSharesHandle::edit_share`]. Any field left `None`
/// preserves the current value. Fields the framework manages
/// internally ([`ShareRecord::share_id`],
/// [`ShareRecord::persisted_vers`], [`ShareRecord::mount_root`],
/// [`ShareRecord::created_at_ms`],
/// [`ShareRecord::last_mounted_at_ms`]) are not editable here —
/// operators who need to change the mount root remove the share
/// and re-add it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareEdits {
    /// New operator-visible alias.
    pub alias: Option<String>,
    /// New CIFS / NFS type. Changing type clears any persisted
    /// dialect so the next mount re-negotiates from scratch.
    pub fstype: Option<FsType>,
    /// New host (IP / DNS).
    pub host: Option<String>,
    /// New remote share path.
    pub path: Option<String>,
    /// New credential shape. Replaces the entire [`Credentials`]
    /// enum — callers who only want to rotate a password key
    /// still supply the full [`Credentials::UserPassword`] with
    /// the new key.
    pub credentials: Option<Credentials>,
    /// New advanced-options string. Empty string clears the
    /// operator-supplied options.
    pub advanced_options: Option<String>,
}

impl ShareEdits {
    /// Whether this edit set, applied to `record`, would change
    /// any field that affects the mount itself (fstype / host /
    /// path / credentials / advanced_options) — i.e. would require
    /// a remount for the change to take effect at the OS layer.
    /// `alias` is operator-visible only and does not require a
    /// remount.
    pub fn is_material_against(&self, record: &ShareRecord) -> bool {
        matches!(&self.fstype, Some(v) if v != &record.fstype)
            || matches!(&self.host, Some(v) if v != &record.host)
            || matches!(&self.path, Some(v) if v != &record.path)
            || matches!(&self.credentials, Some(v) if v != &record.credentials)
            || matches!(
                &self.advanced_options,
                Some(v) if v != &record.advanced_options
            )
    }

    /// Apply this edit set to `record` in-place. Returns whether
    /// any field actually changed, so the caller can skip the
    /// atomic save when the operator submits a no-op edit.
    pub fn apply_to(self, record: &mut ShareRecord) -> bool {
        let mut changed = false;
        if let Some(alias) = self.alias {
            if record.alias != alias {
                record.alias = alias;
                changed = true;
            }
        }
        if let Some(fstype) = self.fstype {
            if record.fstype != fstype {
                record.fstype = fstype;
                // Clearing the persisted dialect on fstype
                // change is a correctness requirement, not a
                // performance choice: a CIFS-only dialect
                // string would be nonsense against an NFS
                // export.
                record.persisted_vers = None;
                changed = true;
            }
        }
        if let Some(host) = self.host {
            if record.host != host {
                record.host = host;
                changed = true;
            }
        }
        if let Some(path) = self.path {
            if record.path != path {
                record.path = path;
                changed = true;
            }
        }
        if let Some(credentials) = self.credentials {
            if record.credentials != credentials {
                record.credentials = credentials;
                changed = true;
            }
        }
        if let Some(advanced_options) = self.advanced_options {
            if record.advanced_options != advanced_options {
                record.advanced_options = advanced_options;
                changed = true;
            }
        }
        changed
    }
}

/// Errors surfaced by [`NetworkSharesState::load`] /
/// [`NetworkSharesState::save`] and the insert / remove helpers.
#[derive(Debug, thiserror::Error)]
pub enum SharesStateError {
    /// Filesystem I/O failure on the shares state file.
    #[error("I/O error on shares state file: {0}")]
    Io(#[from] io::Error),
    /// Deserialisation failed — the shares file on disk does not
    /// parse against the schema this build knows about. Typically
    /// signals hand-edit corruption or forward-migration required.
    #[error("TOML parse error on shares state file: {0}")]
    ParseToml(#[from] toml::de::Error),
    /// Serialisation failed on save — a `ShareRecord` field
    /// contains a shape TOML cannot represent. Should not occur
    /// in the shipped types; guards against future extension.
    #[error("TOML render error on shares state: {0}")]
    RenderToml(#[from] toml::ser::Error),
    /// The persisted state's schema version differs from what
    /// this build supports. Bumps require a migration path in
    /// [`NetworkSharesState::load`] before reaching this error.
    #[error(
        "shares state schema version {found} not supported (this build understands {supported})"
    )]
    UnsupportedSchema {
        /// The version found in the on-disk file.
        found: u32,
        /// The version this build's parser understands.
        supported: u32,
    },
    /// Look-up / removal keyed on an identifier not present in
    /// the current state.
    #[error("no share found with id {id}")]
    ShareNotFound {
        /// The identifier the caller asked for.
        id: ShareId,
    },
    /// The supplied alias was empty or whitespace only.
    ///
    /// The alias is the only handle an operator has on a share
    /// once it is in the list; a blank one cannot be pointed at,
    /// and composing a substitute would name the share something
    /// the operator never typed. The verb refuses and no record
    /// is written.
    #[error("share alias must not be blank")]
    BlankAlias,
    /// The supplied host was empty or whitespace only.
    ///
    /// A share with no host names nothing to reach. The mount
    /// helper would be handed a source with no server in it and
    /// fail at the OS layer with a message about syntax, rather
    /// than about the field the operator left empty.
    #[error("share host must not be blank")]
    BlankHost,
    /// The supplied remote path was empty or whitespace only.
    ///
    /// The path is the CIFS share name or the NFS export. Both
    /// are required to name a target; neither has a meaningful
    /// default this plugin could supply.
    #[error("share path must not be blank")]
    BlankPath,
    /// Insertion collided with an existing record's identifier.
    /// Signals a caller who is minting IDs incorrectly (should
    /// only happen for direct-import flows; the standard mint
    /// path via [`ShareId::new_v4`] never collides).
    #[error("share id {id} is already present in the store")]
    DuplicateShareId {
        /// The colliding identifier.
        id: ShareId,
    },
}

/// Refuse an alias that is empty or whitespace only.
///
/// One rule, both writers: `add_share` and `edit_share` ask it
/// before anything is inserted or saved. It only refuses — it
/// never trims the stored value or substitutes a name, so the
/// record keeps exactly what the operator typed.
fn refuse_blank_alias(alias: &str) -> Result<(), SharesStateError> {
    if alias.trim().is_empty() {
        return Err(SharesStateError::BlankAlias);
    }
    Ok(())
}

/// Refuse a value that is empty or whitespace only, naming the
/// field through the error the caller supplies.
///
/// One predicate for both writers and both fields: `add_share`
/// asks it for the host and the path it was handed, `edit_share`
/// asks it for whichever of the two the edit actually carries.
/// Like the alias rule it only refuses — the stored value is
/// never trimmed and no default is composed, so a record that is
/// accepted holds exactly what the operator typed.
fn refuse_blank_field(
    value: &str,
    blank: SharesStateError,
) -> Result<(), SharesStateError> {
    if value.trim().is_empty() {
        return Err(blank);
    }
    Ok(())
}

/// The on-disk root. One instance per host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkSharesState {
    /// Persistence schema version. Bumps land with a migration
    /// path in [`NetworkSharesState::load`].
    pub schema_version: u32,
    /// Ordered list of configured shares. Creation order is the
    /// operator-visible order in the UI list.
    #[serde(default)]
    pub shares: Vec<ShareRecord>,
}

impl NetworkSharesState {
    /// Fresh, empty state.
    pub fn empty() -> Self {
        Self {
            schema_version: NETWORK_SHARES_SCHEMA_VERSION,
            shares: Vec::new(),
        }
    }

    /// Load state from the given path. Returns
    /// [`NetworkSharesState::empty`] when the file does not
    /// exist (fresh install / no shares configured yet).
    pub fn load(path: &Path) -> Result<Self, SharesStateError> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let state: Self = toml::from_str(&text)?;
                if state.schema_version != NETWORK_SHARES_SCHEMA_VERSION {
                    return Err(SharesStateError::UnsupportedSchema {
                        found: state.schema_version,
                        supported: NETWORK_SHARES_SCHEMA_VERSION,
                    });
                }
                Ok(state)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::empty()),
            Err(e) => Err(e.into()),
        }
    }

    /// Persist state atomically: write to a sibling `<path>.tmp`
    /// then rename over the target. A mid-write crash leaves the
    /// prior version in place; the caller never observes a
    /// partial file.
    pub fn save(&self, path: &Path) -> Result<(), SharesStateError> {
        let text = toml::to_string_pretty(self)?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Look up a share by identifier.
    pub fn find(&self, id: &ShareId) -> Option<&ShareRecord> {
        self.shares.iter().find(|r| &r.share_id == id)
    }

    /// Mutable look-up.
    pub fn find_mut(&mut self, id: &ShareId) -> Option<&mut ShareRecord> {
        self.shares.iter_mut().find(|r| &r.share_id == id)
    }

    /// Append a new share. Returns [`SharesStateError::DuplicateShareId`]
    /// if the identifier is already present.
    pub fn insert(
        &mut self,
        record: ShareRecord,
    ) -> Result<(), SharesStateError> {
        if self.find(&record.share_id).is_some() {
            return Err(SharesStateError::DuplicateShareId {
                id: record.share_id.clone(),
            });
        }
        self.shares.push(record);
        Ok(())
    }

    /// Remove a share by identifier. Returns
    /// [`SharesStateError::ShareNotFound`] if the identifier is
    /// not present.
    pub fn remove(
        &mut self,
        id: &ShareId,
    ) -> Result<ShareRecord, SharesStateError> {
        let idx = self
            .shares
            .iter()
            .position(|r| &r.share_id == id)
            .ok_or_else(|| SharesStateError::ShareNotFound {
                id: id.clone(),
            })?;
        Ok(self.shares.remove(idx))
    }
}

impl Default for NetworkSharesState {
    fn default() -> Self {
        Self::empty()
    }
}

/// Operator-facing surface of the network-shares primitive.
///
/// This trait captures the CRUD half of the design contract in
/// `NETWORK-SOURCES-DESIGN.md` section 5.1. Mount/unmount,
/// discovery, and per-share subscription land in follow-on
/// ships as separate trait methods extending this same
/// interface — consumers written against the CRUD surface
/// continue to compile unchanged when the mount surface lands.
///
/// The primitive owns durable state; every mutating method
/// persists to `<state_dir>/network_shares.toml` atomically
/// before returning. Callers can rely on "the call returned Ok
/// → the record is on disk".
#[async_trait]
pub trait NetworkSharesHandle: Send + Sync {
    /// Return every configured share in creation order.
    async fn list_configured(
        &self,
    ) -> Result<Vec<ShareRecord>, SharesStateError>;

    /// Look up one configured share by identifier.
    async fn get_share(
        &self,
        share_id: &ShareId,
    ) -> Result<Option<ShareRecord>, SharesStateError>;

    /// Add a new share. The record's [`ShareRecord::share_id`]
    /// must be freshly minted; a collision with an existing
    /// share errors with [`SharesStateError::DuplicateShareId`].
    /// Persistence + return happen before the runtime attempts
    /// any mount work.
    async fn add_share(
        &self,
        record: ShareRecord,
    ) -> Result<ShareId, SharesStateError>;

    /// Apply an [`ShareEdits`] partial update to an existing
    /// share. No-op edits (every submitted field already matches
    /// the current value) skip the file write and return
    /// `Ok(false)`. Errors with [`SharesStateError::ShareNotFound`]
    /// when the identifier is not present.
    async fn edit_share(
        &self,
        share_id: &ShareId,
        edits: ShareEdits,
    ) -> Result<bool, SharesStateError>;

    /// Remove a share by identifier. Returns the removed record
    /// so callers can pass it to unmount / cleanup helpers
    /// without an additional look-up. Errors with
    /// [`SharesStateError::ShareNotFound`] when the identifier
    /// is not present.
    async fn remove_share(
        &self,
        share_id: &ShareId,
    ) -> Result<ShareRecord, SharesStateError>;

    /// Attempt to mount the share.
    ///
    /// - For CIFS: if [`ShareRecord::persisted_vers`] is
    ///   `Some(v)`, a single mount attempt is made with that
    ///   dialect (fast-path for known-working NAS). On failure
    ///   the persisted dialect is cleared and the probe ladder
    ///   ([`CIFS_VERS_PROBE_LADDER`]) is iterated lowest-first;
    ///   the first success wins and is persisted back to the
    ///   record. On exhaustion the ladder returns
    ///   [`MountError::DialectProbeExhausted`].
    /// - For NFS: single mount attempt (kernel negotiates the
    ///   version); [`MountReport::negotiated_version`] carries
    ///   the observed value for operator display but the record
    ///   itself keeps [`ShareRecord::persisted_vers`] at `None`.
    ///
    /// On success, [`ShareRecord::last_mounted_at_ms`] is
    /// updated and the record is persisted before returning.
    async fn mount_share(
        &self,
        share_id: &ShareId,
    ) -> Result<MountReport, MountError>;

    /// Unmount the share at its current mount root.
    ///
    /// For CIFS the runtime uses lazy detach (`umount -l`) so
    /// held file handles do not block the operator — the mount
    /// point clears from the mount table immediately and the
    /// backing state releases when the last handle closes. For
    /// NFS the runtime performs a plain `umount`; the kernel
    /// handles busy-NFS differently and lazy detach masks real
    /// leaks there.
    ///
    /// Returns [`MountError::ShareNotFound`] if the identifier
    /// is not present. Returns [`MountError::MountFailed`] if
    /// the subprocess exits non-zero (e.g., mount point not
    /// currently mounted).
    async fn unmount_share(&self, share_id: &ShareId)
        -> Result<(), MountError>;

    /// Return the current cached list of discovered NAS
    /// devices. Empty until [`Self::refresh_discovery`] has been
    /// called at least once.
    async fn list_discovered(&self) -> Vec<DiscoveredNas>;

    /// Trigger an operator-visible discovery sweep:
    ///
    /// 1. Run `avahi-browse -atrkp _smb._tcp` to enumerate every
    ///    SMB advertisement on the LAN (18 s deadline —
    ///    coreutils `timeout(1)` semantics apply).
    /// 2. For each discovered `(name, ip)` pair, run
    ///    `smbclient -N -L <ip> -m SMB3_11 --debuglevel=4`
    ///    (15 s deadline) to enumerate the share list and
    ///    extract the negotiated dialect.
    /// 3. Replace the cache with the fresh result; return the
    ///    fresh list on Ok.
    ///
    /// A subprocess failure at step 1 keeps the prior cache
    /// intact — the operator UI never observes an empty list
    /// resulting from a transient probe failure. Per-host
    /// smbclient failures at step 2 are non-fatal: the NAS is
    /// included in the result with an empty share list and
    /// `advertised_dialect = None`.
    async fn refresh_discovery(&self)
        -> Result<Vec<DiscoveredNas>, MountError>;
}

/// Outcome of a successful mount attempt. Surfaced to the
/// operator UI via [`NetworkSharesHandle::mount_share`] and
/// (in follow-on ships) via the per-share subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountReport {
    /// The share this report describes.
    pub share_id: ShareId,
    /// The mount root the share is available at (usually
    /// `/var/lib/evo/music/NAS/<sanitized_alias>`).
    pub mount_root: PathBuf,
    /// For CIFS, the negotiated dialect string (e.g. `"3.0"`);
    /// for NFS, the version string parsed from `/proc/mounts`
    /// after mount (e.g. `"4.2"`). `None` when the runtime
    /// cannot determine the version (typically transient
    /// filesystems in tests).
    pub negotiated_version: Option<String>,
    /// Wall-clock milliseconds elapsed from mount-attempt-start
    /// to mount-successful. For CIFS this includes the probe
    /// ladder's failed attempts prior to the first success.
    pub elapsed_ms: u64,
}

/// Whether waiting can change the outcome of a failed mount.
///
/// The remount pass runs on a cadence, so it needs to know the
/// difference between "the NAS was still booting" and "the
/// password is wrong". Re-attempting the second every few
/// minutes is a credential storm against the server, and it
/// buries the real state under a churn of identical failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// Conditions outside this device may change on their own —
    /// a cable goes back in, a NAS finishes booting, the station
    /// reassociates. Worth another attempt.
    Transient,
    /// Nothing changes by waiting. The operator has to act:
    /// stock the password on the share's Edit dialog, fix the
    /// credential, restore the share on the server.
    Permanent,
    /// The host has not answered yet. Worth retrying, but by
    /// asking the host again rather than by re-running a mount:
    /// a mount attempt against an absent server burns the whole
    /// dialect ladder and its timeouts before failing, which is
    /// how a five-minute remount silence appears to an operator
    /// whose NAS came back thirty seconds ago.
    Unreachable,
}

impl MountError {
    /// Whether the remount pass should try this share again.
    ///
    /// Matched exhaustively on purpose: a new error variant is a
    /// compile error here, so the person adding it decides what
    /// the retry loop does with it rather than inheriting a
    /// default that quietly storms someone's NAS.
    pub fn failure_class(&self) -> FailureClass {
        match self {
            // The credential family. Every one of these needs a
            // person, and re-attempting is exactly the storm
            // this classification exists to stop.
            Self::AuthenticationRefused { .. }
            | Self::CredentialMissing { .. }
            | Self::CredentialStoreUnavailable => FailureClass::Permanent,

            // No record to mount. A retry cannot invent one.
            Self::ShareNotFound { .. } => FailureClass::Permanent,

            // Wire, protocol and host-reachability failures. A
            // NAS that was not answering may be answering now.
            // Dialect exhaustion is explicitly the non-auth
            // branch — auth short-circuits above — so it belongs
            // here rather than with the credential family.
            Self::HostUnreachable { .. } => FailureClass::Unreachable,

            Self::DialectProbeExhausted { .. }
            | Self::Timeout { .. }
            | Self::SubprocessIo(_)
            | Self::Busy { .. }
            | Self::MountFailed { .. } => FailureClass::Transient,

            // Local conditions that clear on their own: a raced
            // directory removal the next attempt re-creates, a
            // full disk, a filesystem that was briefly read-only.
            Self::MountDirectoryMissing { .. }
            | Self::CredentialStoreWriteFailed { .. }
            | Self::Persistence(_) => FailureClass::Transient,
        }
    }
}

/// Errors surfaced by [`NetworkSharesHandle::mount_share`].
/// Distinct classes so operator UI can render the right
/// remediation ("check credentials" vs "check host is
/// reachable" vs "share path missing on server").
#[derive(Debug, thiserror::Error)]
pub enum MountError {
    /// The share host did not answer on its service port, so no
    /// mount was attempted.
    ///
    /// Distinct from [`Self::DialectProbeExhausted`] on purpose:
    /// exhaustion means every dialect was offered and refused,
    /// which is a statement about the server's SMB support. A
    /// host that never answered has said nothing about dialects,
    /// and reporting exhaustion there sends an operator to look
    /// at their NAS configuration over what is usually a NAS that
    /// is simply off.
    #[error("share host {host}:{port} did not answer")]
    HostUnreachable {
        /// The host this runtime tried to reach.
        host: String,
        /// The service port for the share's filesystem type.
        port: u16,
    },

    /// Look-up failed — no share record for this ID.
    #[error("share {id} not found")]
    ShareNotFound {
        /// The identifier the caller asked to mount.
        id: ShareId,
    },
    /// State persistence failed (writing `persisted_vers` back
    /// after successful probe / clearing on stale-dialect
    /// failure).
    #[error("persistence error while updating share state: {0}")]
    Persistence(#[from] SharesStateError),
    /// Password credential required by the share record but the
    /// framework credential vault did not return bytes for the
    /// declared key.
    ///
    /// This is a refusal, not a request: the plugin raises no
    /// password card. The operator stocks the secret on the
    /// share's Add / Edit dialog and connects again. Classed
    /// Permanent, so the remount cadence does not re-ask for
    /// something no amount of waiting supplies.
    ///
    /// The message below is the operator-facing wording the
    /// glass maps on. Changing it moves a contract that lives
    /// in another repo.
    #[error("credential vault has no entry for key {key}")]
    CredentialMissing {
        /// The credential-vault key the record referenced.
        key: String,
    },
    /// The plugin was wired without a read-write credential
    /// store, so a password supplied on the Add / Edit dialog
    /// has nowhere to be persisted. Legacy fixtures only; the
    /// production wiring in `lib.rs` always installs the
    /// file-backed store, so this variant never fires on the
    /// reference distribution.
    #[error(
        "runtime was wired without a credential store; \
         cannot prompt for password"
    )]
    CredentialStoreUnavailable,
    /// The per-share mount directory (`mount_root`) could not be
    /// created before the mount attempt. Rare — the plugin's
    /// service identity owns the NAS root by installer contract,
    /// and `create_dir_all` needs no elevation on a directory
    /// the caller owns. Distinct from
    /// [`MountError::DialectProbeExhausted`] so the operator UI
    /// renders the honest cause instead of a protocol
    /// diagnosis. When the mount helper itself returns ENOENT
    /// (typically because the plugin's own mkdir succeeded but a
    /// vendor init script raced and removed the directory), the
    /// same variant fires from the stderr short-circuit.
    #[error(
        "mount directory {mount_root} could not be prepared for share {id}: {reason}"
    )]
    MountDirectoryMissing {
        /// The share that failed at the directory stage.
        id: ShareId,
        /// The mount root the plugin tried to create or that
        /// mount.cifs / mount.nfs could not find.
        mount_root: PathBuf,
        /// Operator-readable reason (IO error from `mkdir_all`
        /// on the plugin side, or the ENOENT-shaped stderr
        /// snippet from the mount helper).
        reason: String,
    },
    /// A password supplied on the Add / Edit dialog could not be
    /// written to the credential store at the IO layer. Rare — the
    /// framework guarantees the credentials directory is
    /// writable and mode 0700 — but a full disk or a filesystem
    /// remount to read-only would surface here.
    #[error("credential store write failed for key {key}: {reason}")]
    CredentialStoreWriteFailed {
        /// The credential-vault key the write targeted.
        key: String,
        /// Verbatim IO error.
        reason: String,
    },
    /// Subprocess invocation of `mount` failed at the process
    /// layer — the executable was not found, the runtime could
    /// not spawn it, or I/O error while collecting output.
    #[error("mount subprocess I/O error: {0}")]
    SubprocessIo(String),
    /// mount attempt timed out. Set by the executor when the
    /// caller-supplied deadline expired before the child exited.
    #[error("mount timed out after {timeout_ms}ms for share {id}")]
    Timeout {
        /// The share identifier that timed out.
        id: ShareId,
        /// The deadline the executor honoured, in milliseconds.
        timeout_ms: u64,
    },
    /// CIFS dialect probe iterated the full [`CIFS_VERS_PROBE_LADDER`]
    /// and no dialect succeeded WITHOUT hitting an auth-refusal.
    /// Reserved for the case where every attempt failed at the
    /// wire / dialect layer (protocol / negotiation), not the
    /// auth layer. Auth-refusal short-circuits to
    /// [`MountError::AuthenticationRefused`] to avoid the
    /// operator-confusing mislabelling ("dialect probe exhausted"
    /// when the credential was actually wrong).
    ///
    /// `last_error` is part of the Display string so the operator
    /// UI never shows a bare ladder list without the underlying
    /// helper reason (journal-classified stderr when available).
    #[error(
        "CIFS dialect probe exhausted; attempted: {attempted:?}; \
         last_error: {last_error}"
    )]
    DialectProbeExhausted {
        /// The dialects that were tried, in order.
        attempted: Vec<String>,
        /// The last error's exit code + stderr snippet, for
        /// operator visibility.
        last_error: String,
    },
    /// The unmount was refused because the mount is still in
    /// use, with whatever held it at the moment of refusal.
    ///
    /// Distinct from [`Self::MountFailed`] on purpose: a busy
    /// mount is not a broken one. The operator can stop the
    /// holder and try again, and the glass can say who to stop
    /// instead of printing a subprocess line. Mirrors
    /// `storage.usb`'s `safe_remove` refusal so both removals
    /// answer the same shape.
    ///
    /// `holders` is best-effort `fuser -m` output as
    /// `"<pid>:<comm>"`; empty when `fuser` is absent or the
    /// kernel names nobody.
    #[error(
        "unmount refused for share {id}: target is busy{}",
        if holders.is_empty() {
            String::new()
        } else {
            format!("; held by {}", holders.join(", "))
        }
    )]
    Busy {
        /// Share whose unmount was refused.
        id: ShareId,
        /// Processes holding the mount, `"<pid>:<comm>"`.
        holders: Vec<String>,
    },
    /// The mount helper refused authentication (typically exit
    /// 13 / EACCES with an "NT_STATUS_LOGON_FAILURE" or
    /// "Permission denied" stderr fragment on CIFS; exit 32 with
    /// "access denied" on NFS). Distinct from dialect exhaustion
    /// so the operator UI renders "check username / password /
    /// domain", not "unsupported protocol version".
    #[error(
        "authentication refused for share {id}: exit={exit_code:?}, stderr={stderr}"
    )]
    AuthenticationRefused {
        /// The share that refused auth.
        id: ShareId,
        /// The mount process's exit code (`None` if terminated
        /// by signal).
        exit_code: Option<i32>,
        /// Verbatim stderr snippet (bounded by the executor).
        stderr: String,
    },
    /// mount returned non-zero. Verbatim stderr snippet
    /// preserved so operator UI can render an operator-legible
    /// reason.
    #[error(
        "mount failed for share {id}: exit={exit_code:?}, stderr={stderr}"
    )]
    MountFailed {
        /// The share that failed to mount.
        id: ShareId,
        /// The mount process's exit code (`None` if terminated
        /// by signal).
        exit_code: Option<i32>,
        /// Verbatim stderr snippet (bounded by the executor).
        stderr: String,
    },
}

/// Result of a subprocess invocation. Mirrors
/// [`std::process::Output`] but as a plain data shape decoupled
/// from `std::process` for testability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit code, or `None` if terminated by signal.
    pub exit_code: Option<i32>,
    /// Captured stdout bytes.
    pub stdout: Vec<u8>,
    /// Captured stderr bytes.
    pub stderr: Vec<u8>,
}

/// Result of [`MountExecutor::run_until_deadline`]: the captured
/// output, and whether the deadline (rather than the child's own
/// exit) ended the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadlineOutput {
    /// What the child wrote before it ended. When
    /// [`Self::deadline_hit`] is set, `exit_code` is `None` (the
    /// child was killed) and `stdout` holds complete lines only.
    pub output: CommandOutput,
    /// `true` when the deadline expired before the child exited.
    pub deadline_hit: bool,
}

/// What one `avahi-browse` sweep found, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BrowseOutcome {
    /// `(name, ip)` of each resolved host, this device left out.
    hosts: Vec<(String, String)>,
    /// `true` when the browse deadline, not the browser, ended it.
    deadline_hit: bool,
    /// `true` when the browser printed at least one resolved
    /// record, before this device was left out. A device that is
    /// the only one on its LAN still counts as an answer.
    resolved_any: bool,
}

/// Abstraction over subprocess execution so tests can inject a
/// mock. Production impl is [`SubprocessMountExecutor`].
#[async_trait]
pub trait MountExecutor: Send + Sync {
    /// Run `program` with `args` (both as byte-safe strings) and
    /// return the captured output. Implementations may enforce
    /// a deadline via `timeout_ms`; on timeout, they return
    /// [`MountError::Timeout`].
    async fn run(
        &self,
        program: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<CommandOutput, MountError>;

    /// Run a command whose deadline is how it normally ends, such
    /// as a browser that keeps listening until it is cut off.
    ///
    /// A child that exits before `timeout_ms` returns its output
    /// with `deadline_hit` unset, exactly as [`Self::run`] would.
    /// At the deadline the child is killed and the output it had
    /// written is returned with `deadline_hit` set; the deadline
    /// is not an error. Spawn and I/O failures stay errors.
    ///
    /// The default runs [`Self::run`], so an executor that only
    /// implements `run` never reports a deadline here.
    async fn run_until_deadline(
        &self,
        program: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<DeadlineOutput, MountError> {
        let output = self.run(program, args, timeout_ms).await?;
        Ok(DeadlineOutput {
            output,
            deadline_hit: false,
        })
    }
}

/// Production [`MountExecutor`] that spawns real subprocesses
/// via `tokio::process::Command`. Applies a wall-clock timeout
/// using `tokio::time::timeout`; on expiry the child is killed
/// and the executor returns [`MountError::Timeout`].
#[derive(Debug, Default, Clone)]
pub struct SubprocessMountExecutor;

#[async_trait]
impl MountExecutor for SubprocessMountExecutor {
    async fn run(
        &self,
        program: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<CommandOutput, MountError> {
        use tokio::process::Command;
        use tokio::time::{timeout, Duration};

        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.stdin(std::process::Stdio::null());

        let child = cmd
            .spawn()
            .map_err(|e| MountError::SubprocessIo(e.to_string()))?;

        let deadline = Duration::from_millis(timeout_ms);
        let wait = child.wait_with_output();
        match timeout(deadline, wait).await {
            Ok(Ok(output)) => Ok(CommandOutput {
                exit_code: output.status.code(),
                stdout: output.stdout,
                stderr: output.stderr,
            }),
            Ok(Err(e)) => Err(MountError::SubprocessIo(e.to_string())),
            Err(_elapsed) => {
                // On timeout the wait_with_output above already
                // consumed the child; no explicit kill path.
                // The next boot / retry will surface the same
                // deadline if the fault persists.
                Err(MountError::SubprocessIo(format!(
                    "mount subprocess exceeded {}ms deadline",
                    timeout_ms
                )))
            }
        }
    }

    async fn run_until_deadline(
        &self,
        program: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<DeadlineOutput, MountError> {
        use tokio::io::AsyncReadExt;
        use tokio::process::Command;
        use tokio::time::{timeout, Duration};

        let io_err =
            |e: std::io::Error| MountError::SubprocessIo(e.to_string());

        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.stdin(std::process::Stdio::null());
        // A cancelled call takes its child with it.
        cmd.kill_on_drop(true);

        let mut child = cmd.spawn().map_err(io_err)?;
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        // The buffers fill as the child writes, so what it had
        // written when the deadline hit is still here afterwards.
        let finished = {
            let read_stdout = async {
                match stdout_pipe.as_mut() {
                    Some(p) => p.read_to_end(&mut stdout).await.map(|_| ()),
                    None => Ok(()),
                }
            };
            let read_stderr = async {
                match stderr_pipe.as_mut() {
                    Some(p) => p.read_to_end(&mut stderr).await.map(|_| ()),
                    None => Ok(()),
                }
            };
            let work =
                async { tokio::join!(read_stdout, read_stderr, child.wait()) };
            timeout(Duration::from_millis(timeout_ms), work).await
        };

        match finished {
            Ok((out_res, err_res, status)) => {
                out_res.map_err(io_err)?;
                err_res.map_err(io_err)?;
                let status = status.map_err(io_err)?;
                Ok(DeadlineOutput {
                    output: CommandOutput {
                        exit_code: status.code(),
                        stdout,
                        stderr,
                    },
                    deadline_hit: false,
                })
            }
            Err(_elapsed) => {
                // The deadline ends the run: kill the child and
                // reap it so nothing outlives the call.
                let _ = child.start_kill();
                let _ = timeout(Duration::from_secs(2), child.wait()).await;
                // Take what the child had already written. The
                // bound covers a grandchild that still holds the
                // pipe open.
                if let Some(p) = stdout_pipe.as_mut() {
                    let _ = timeout(
                        Duration::from_millis(200),
                        p.read_to_end(&mut stdout),
                    )
                    .await;
                }
                // The kill can land inside a line. Keep complete
                // lines only; a cut-off record parses as a record
                // with a wrong field.
                match stdout.iter().rposition(|b| *b == b'\n') {
                    Some(end) => stdout.truncate(end + 1),
                    None => stdout.clear(),
                }
                Ok(DeadlineOutput {
                    output: CommandOutput {
                        exit_code: None,
                        stdout,
                        stderr,
                    },
                    deadline_hit: true,
                })
            }
        }
    }
}

/// Look up the bytes for a credential key. Trait so tests can
/// mock the credential vault interaction without pulling in the
/// full `crate::credentials::CredentialVault` fixture.
#[async_trait]
pub trait CredentialFetcher: Send + Sync {
    /// Return the password bytes for `credential_key`, or
    /// `None` if the vault has no entry.
    async fn fetch_password(&self, credential_key: &str) -> Option<Vec<u8>>;
}

/// A [`CredentialFetcher`] that always returns `None`. Used by
/// the framework default constructor for guest-only-configuration
/// scenarios, and by tests that never exercise the password path.
#[derive(Debug, Default, Clone)]
pub struct NoCredentialFetcher;

#[async_trait]
impl CredentialFetcher for NoCredentialFetcher {
    async fn fetch_password(&self, _credential_key: &str) -> Option<Vec<u8>> {
        None
    }
}

/// Newtype adapter that lets an `Arc<dyn CredentialStore>` satisfy
/// `Arc<dyn CredentialFetcher>` without a trait-upcasting cast
/// (unstable before Rust 1.86 — see rust-lang/rust#65991). Delegates
/// `fetch_password` to the wrapped store's `CredentialFetcher` impl,
/// which every `CredentialStore` provides via the supertrait bound
/// declared below.
struct CredentialStoreAsFetcher(Arc<dyn CredentialStore>);

#[async_trait]
impl CredentialFetcher for CredentialStoreAsFetcher {
    async fn fetch_password(&self, credential_key: &str) -> Option<Vec<u8>> {
        self.0.fetch_password(credential_key).await
    }
}

/// Read-write credential store. Extends [`CredentialFetcher`] with
/// `store_password`, used to persist a password the operator typed
/// on the Add / Edit dialog into the plugin's credentials
/// directory. Nothing else stocks it: this plugin raises no
/// password card. The framework guarantees the credentials directory is
/// mode-0600 and scoped to this plugin's identity; each entry is a
/// file named for the `credential_key` a share record references.
#[async_trait]
pub trait CredentialStore: CredentialFetcher {
    /// Persist `value` under `credential_key`. Overwrites any prior
    /// entry. Returns Err on IO failure (unwritable directory,
    /// out-of-disk, etc.); success guarantees a subsequent
    /// `fetch_password(credential_key)` on the same store instance
    /// returns `Some(value)`.
    async fn store_password(
        &self,
        credential_key: &str,
        value: &[u8],
    ) -> Result<(), CredentialStoreError>;

    /// Remove the vault entry for `credential_key`. Idempotent —
    /// deleting an already-absent entry succeeds silently. Used
    /// by `mount_share` when the mount helper reports
    /// `AuthenticationRefused`: the stored secret is the one the
    /// server just rejected, so it is dropped rather than
    /// re-offered. The next mount refuses with
    /// [`MountError::CredentialMissing`] until the operator
    /// stocks the current password on the Edit dialog (NAS-side
    /// password rotation). See NETWORK-SOURCES-DESIGN.md §5.6.5.
    async fn delete_password(
        &self,
        credential_key: &str,
    ) -> Result<(), CredentialStoreError>;
}

/// Error kinds a [`CredentialStore::store_password`] call can
/// surface. Kept narrow so the operator UI has a small vocabulary
/// to render.
#[derive(Debug, thiserror::Error)]
pub enum CredentialStoreError {
    /// The `credential_key` failed the store's identifier policy
    /// (empty, path-traversal characters, oversize). Message names
    /// the failing constraint.
    #[error("invalid credential_key: {0}")]
    InvalidKey(String),
    /// Filesystem-side failure — write refused, disk full, etc.
    #[error("credential store IO: {0}")]
    Io(#[from] io::Error),
}

/// File-backed [`CredentialStore`] that reads and writes files
/// under a plugin's credentials directory. Each entry is one file
/// named for the `credential_key`; the file contents are the raw
/// password bytes.
///
/// Path safety: `credential_key` is validated against
/// `[A-Za-z0-9._-]+` to prevent traversal via `..` or `/`. The
/// framework's `credentials_dir` is already mode-0600 and scoped
/// to the plugin, so a valid key resolves to a single file the
/// plugin owns exclusively. Written files are set to mode 0600
/// even though the parent directory is already restrictive; the
/// intent is to survive umask oddities on vendor targets.
#[derive(Debug, Clone)]
pub struct FileCredentialStore {
    root: PathBuf,
}

impl FileCredentialStore {
    /// Construct a store backed by `root`. The directory is
    /// expected to exist with mode 0700 from the framework's
    /// per-plugin credentials-dir provisioning; the store does
    /// not create it.
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub(crate) fn validate_key(key: &str) -> Result<(), CredentialStoreError> {
        if key.is_empty() {
            return Err(CredentialStoreError::InvalidKey(
                "credential_key is empty".into(),
            ));
        }
        if key.len() > 128 {
            return Err(CredentialStoreError::InvalidKey(
                "credential_key exceeds 128 chars".into(),
            ));
        }
        for c in key.chars() {
            let ok = c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
            if !ok {
                return Err(CredentialStoreError::InvalidKey(format!(
                    "credential_key contains disallowed char `{c}`; permitted set is [A-Za-z0-9._-]"
                )));
            }
        }
        Ok(())
    }

    fn key_path(&self, key: &str) -> PathBuf {
        self.root.join(key)
    }
}

#[async_trait]
impl CredentialFetcher for FileCredentialStore {
    async fn fetch_password(&self, credential_key: &str) -> Option<Vec<u8>> {
        if Self::validate_key(credential_key).is_err() {
            return None;
        }
        let path = self.key_path(credential_key);
        // Small read (typical password: <1 KiB), so the
        // synchronous std::fs is fine — the surrounding
        // `mount_share` is already spawning subprocesses on the
        // order of 10s of ms.
        tokio::task::spawn_blocking(move || std::fs::read(path))
            .await
            .ok()
            .and_then(|r| r.ok())
    }
}

#[async_trait]
impl CredentialStore for FileCredentialStore {
    async fn store_password(
        &self,
        credential_key: &str,
        value: &[u8],
    ) -> Result<(), CredentialStoreError> {
        Self::validate_key(credential_key)?;
        let path = self.key_path(credential_key);
        // Write via a temp file + rename for atomicity — a mid-
        // write crash never leaves a truncated password on disk.
        // std::fs on spawn_blocking so we don't add a tokio "fs"
        // feature dependency for a one-shot write.
        let tmp = self.root.join(format!(".{credential_key}.tmp"));
        let value = value.to_vec();
        let tmp_clone = tmp.clone();
        let path_clone = path.clone();
        tokio::task::spawn_blocking(move || -> Result<(), io::Error> {
            std::fs::write(&tmp_clone, &value)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perms = std::fs::Permissions::from_mode(0o600);
                std::fs::set_permissions(&tmp_clone, perms)?;
            }
            std::fs::rename(&tmp_clone, &path_clone)?;
            Ok(())
        })
        .await
        .map_err(|e| {
            CredentialStoreError::Io(io::Error::other(format!(
                "credential store write task panicked: {e}"
            )))
        })??;
        Ok(())
    }

    async fn delete_password(
        &self,
        credential_key: &str,
    ) -> Result<(), CredentialStoreError> {
        Self::validate_key(credential_key)?;
        let path = self.key_path(credential_key);
        tokio::task::spawn_blocking(move || -> Result<(), io::Error> {
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                // Idempotent: an already-absent entry is a
                // no-op — the caller's contract is "make sure
                // this key is not in the vault", not "an entry
                // was present and we removed it".
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        })
        .await
        .map_err(|e| {
            CredentialStoreError::Io(io::Error::other(format!(
                "credential store delete task panicked: {e}"
            )))
        })??;
        Ok(())
    }
}

/// Framework credential-vault-backed [`CredentialStore`].
///
/// Bridges the plugin's local `CredentialStore` trait to the
/// framework primitive delivered on
/// `LoadContext::credential_vault`. The plugin's mount code
/// continues to see the same trait; the storage boundary shifts
/// from per-plugin plaintext files to the framework's per-plugin-
/// scoped vault under one shared substrate.
pub struct VaultCredentialStore {
    handle: Arc<dyn evo_plugin_sdk::contract::context::CredentialVaultHandle>,
}

impl std::fmt::Debug for VaultCredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultCredentialStore")
            .field("handle", &"<dyn CredentialVaultHandle>")
            .finish()
    }
}

impl VaultCredentialStore {
    /// Wrap a per-plugin-scoped framework credential vault handle
    /// under the plugin's local `CredentialStore` trait.
    pub fn new(
        handle: Arc<
            dyn evo_plugin_sdk::contract::context::CredentialVaultHandle,
        >,
    ) -> Self {
        Self { handle }
    }

    fn map_error(
        e: evo_plugin_sdk::contract::context::CredentialVaultError,
    ) -> CredentialStoreError {
        CredentialStoreError::Io(io::Error::other(format!("vault: {e}")))
    }
}

#[async_trait]
impl CredentialFetcher for VaultCredentialStore {
    async fn fetch_password(&self, credential_key: &str) -> Option<Vec<u8>> {
        self.handle
            .fetch(credential_key.to_string())
            .await
            .ok()
            .flatten()
    }
}

#[async_trait]
impl CredentialStore for VaultCredentialStore {
    async fn store_password(
        &self,
        credential_key: &str,
        value: &[u8],
    ) -> Result<(), CredentialStoreError> {
        let metadata = evo_plugin_sdk::contract::context::CredentialMetadata {
            display_name: Some(format!(
                "network.shares SMB credential — {credential_key}"
            )),
            expires_at_ms: None,
            uninstall_policy:
                evo_plugin_sdk::contract::context::UninstallPolicy::PreserveForReinstall,
        };
        self.handle
            .store(credential_key.to_string(), value.to_vec(), metadata)
            .await
            .map_err(Self::map_error)
    }

    async fn delete_password(
        &self,
        credential_key: &str,
    ) -> Result<(), CredentialStoreError> {
        self.handle
            .delete(credential_key.to_string())
            .await
            .map_err(Self::map_error)
    }
}

/// One-shot migration: read every plaintext credential file under
/// `credentials_dir` (pre-substrate `FileCredentialStore` shape),
/// upsert each into the framework vault, then remove the original
/// file. Idempotent — a second boot finds no files and returns
/// zero-migrated.
///
/// Called at plugin load once, before the runtime opens against
/// the vault-backed store. Failure of the migration for a specific
/// file is logged and does not abort the boot — the plugin will
/// simply refuse that share's mount until the operator re-enters
/// the affected credential on its Edit dialog.
pub async fn migrate_plaintext_credentials_into_vault(
    credentials_dir: &std::path::Path,
    handle: Arc<dyn evo_plugin_sdk::contract::context::CredentialVaultHandle>,
) -> Result<usize, io::Error> {
    let dir = credentials_dir.to_path_buf();
    let entries = match tokio::task::spawn_blocking(
        move || -> Result<Vec<std::path::PathBuf>, io::Error> {
            let mut out = Vec::new();
            let rd = match std::fs::read_dir(&dir) {
                Ok(r) => r,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(out);
                }
                Err(e) => return Err(e),
            };
            for entry in rd {
                let entry = entry?;
                if entry.file_type()?.is_file() {
                    out.push(entry.path());
                }
            }
            Ok(out)
        },
    )
    .await
    {
        Ok(inner) => inner?,
        Err(e) => return Err(io::Error::other(format!("scan task: {e}"))),
    };

    let mut migrated = 0usize;
    for path in entries {
        let key = match path.file_name().and_then(|n| n.to_str()) {
            Some(k) => k.to_string(),
            None => {
                tracing::warn!(
                    path = %path.display(),
                    "migration skipping non-utf8 credential file name"
                );
                continue;
            }
        };
        // Only migrate keys the FileCredentialStore itself would
        // have accepted; anything else was not the plugin's file.
        if FileCredentialStore::validate_key(&key).is_err() {
            continue;
        }
        let value = match tokio::task::spawn_blocking({
            let p = path.clone();
            move || std::fs::read(p)
        })
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "migration read failed; skipping"
                );
                continue;
            }
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "migration read task panicked; skipping"
                );
                continue;
            }
        };
        let metadata = evo_plugin_sdk::contract::context::CredentialMetadata {
            display_name: Some(format!(
                "network.shares SMB credential — {key} (migrated from disk)"
            )),
            expires_at_ms: None,
            uninstall_policy:
                evo_plugin_sdk::contract::context::UninstallPolicy::PreserveForReinstall,
        };
        if let Err(e) = handle.store(key.clone(), value.clone(), metadata).await
        {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "migration vault store failed; leaving file in place"
            );
            continue;
        }
        // Vault write succeeded — remove the original file.
        if let Err(e) = tokio::task::spawn_blocking({
            let p = path.clone();
            move || std::fs::remove_file(p)
        })
        .await
        .map(|r| r.map_err(io::Error::other))
        {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "migration succeeded but failed to remove original file; \
                 will re-migrate idempotently on next boot"
            );
        }
        migrated += 1;
    }
    Ok(migrated)
}

/// Default subprocess timeout for a single mount attempt (30 s).
/// Matches the volumio-evo reference implementation's per-attempt
/// budget; the full CIFS probe ladder therefore has a worst-case
/// wall-clock of 5 × 30 s = 150 s before
/// [`MountError::DialectProbeExhausted`] fires.
pub const DEFAULT_MOUNT_TIMEOUT_MS: u64 = 30_000;

/// Default subprocess timeout for `avahi-browse` (18 s). Lifted
/// verbatim from the volumio-evo reference. The deadline ends the
/// browse: [`MountExecutor::run_until_deadline`] kills the
/// browser at this deadline and discovery uses whatever complete
/// entries the browser had emitted to stdout up to that point.
pub const DEFAULT_AVAHI_BROWSE_TIMEOUT_MS: u64 = 18_000;

/// Default subprocess timeout for `smbclient -L <ip>` (15 s per
/// host). Also lifted verbatim from volumio-evo. Discovery
/// budgets a fixed per-host timeout so a single unresponsive
/// NAS cannot stall the whole sweep.
pub const DEFAULT_SMBCLIENT_TIMEOUT_MS: u64 = 15_000;

/// Build the argument list for a CIFS mount attempt.
///
/// The resulting args are for the `/bin/mount` binary (not the
/// framework path; the caller supplies the program). Format:
///
/// ```text
/// -t cifs -o vers=<dialect>,<framework-defaults>,<operator-options>
///     //<host>/<path> <mount_root>
/// ```
///
/// Framework defaults: `ro,noauto,iocharset=utf8`. Operator can
/// override any of these via [`ShareRecord::advanced_options`]
/// (later definition wins in kernel option parsing).
///
/// Credentials handling:
/// - [`Credentials::Guest`] → adds `guest`.
/// - [`Credentials::UserPassword`] → the caller passes a
///   `credentials_file` path (the runtime writes it earlier
///   with `username=`, `password=`, and optionally `domain=`
///   lines at mode 0600); this function only adds
///   `credentials=<path>` to the option list. Passwords NEVER
///   travel on argv — `ps` and audit logs never see the value.
/// - [`Credentials::KeyFile`] → adds `credentials=<path>`
///   pointing at the operator-managed key file.
///
/// This function is pure — no I/O, no clock, no state — so it
/// is trivially unit-testable and the tests can assert exact
/// argument shape.
pub fn build_cifs_mount_args(
    record: &ShareRecord,
    dialect: &str,
    credentials_file: Option<&Path>,
) -> Vec<String> {
    let mut options: Vec<String> = vec![
        format!("vers={}", dialect),
        "ro".to_string(),
        "noauto".to_string(),
        "iocharset=utf8".to_string(),
    ];

    match &record.credentials {
        Credentials::Guest => options.push("guest".to_string()),
        Credentials::UserPassword { .. } => {
            if let Some(path) = credentials_file {
                options.push(format!("credentials={}", path.display()));
            }
            // else: caller failed to stage the credentials file —
            // options list has no username/password, mount.cifs
            // falls back to anonymous and the auth-refusal parser
            // surfaces the honest error.
        }
        Credentials::KeyFile { path } => {
            options.push(format!("credentials={}", path.display()));
        }
    }

    if !record.advanced_options.is_empty() {
        options.push(record.advanced_options.clone());
    }

    let remote = format!(
        "//{host}/{path}",
        host = record.host,
        path = record.path.trim_start_matches('/'),
    );

    // `systemd-mount --collect --type=<fs> --options=<opts>
    // <remote> <mount_point>` — argv shape per NETWORK-SOURCES-
    // DESIGN.md §5.6. The transient .mount unit lives at PID 1
    // in the host namespace, so the mount is visible to every
    // sibling systemd unit (mpd, artwork, metadata). `--collect`
    // garbage-collects the unit on failure.
    vec![
        "--collect".to_string(),
        format!("--type={}", FsType::Cifs.as_mount_type()),
        format!("--options={}", options.join(",")),
        remote,
        record.mount_root.to_string_lossy().into_owned(),
    ]
}

/// RAII guard that deletes the staged mount-credentials file on
/// drop, so a mid-mount panic or early return still leaves no
/// password bytes on disk after this function returns. Deletion
/// errors are logged at debug (nothing sensitive to expose;
/// nothing operational to remediate — the next mount attempt
/// overwrites the file anyway).
pub struct MountCredentialsFileGuard(PathBuf);

impl Drop for MountCredentialsFileGuard {
    fn drop(&mut self) {
        // Best-effort delete. std::fs::remove_file is synchronous
        // but the file is tiny and Drop is not on the hot path.
        if let Err(e) = std::fs::remove_file(&self.0) {
            tracing::debug!(
                path = %self.0.display(),
                error = %e,
                "mount credentials file cleanup failed"
            );
        }
    }
}

/// Compute the transient systemd .mount unit name for a mount
/// point, per systemd's escape rules (`systemd-escape --path
/// --suffix=mount`). Used to fetch the real mount.cifs / mount.nfs
/// stderr from the unit's journal after `systemd-mount` returns
/// its opaque "Job failed" message.
///
/// Rules:
/// - Strip leading `/`.
/// - Escape `\` and `-` and control / non-ASCII characters as
///   `\xHH`.
/// - Replace `/` with `-`.
/// - Append `.mount`.
///
/// Special case: `/` maps to `-.mount` per systemd convention
/// (the root itself is escaped to `-`).
pub fn systemd_mount_unit_name(mount_root: &Path) -> String {
    let s = mount_root.to_string_lossy();
    let stripped = s.strip_prefix('/').unwrap_or(&s);
    if stripped.is_empty() {
        return "-.mount".to_string();
    }
    let mut out = String::with_capacity(stripped.len() + 8);
    for c in stripped.chars() {
        match c {
            '/' => out.push('-'),
            '-' | '\\' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if c.is_ascii_alphanumeric()
                || c == '_'
                || c == '.'
                || c == ':' =>
            {
                out.push(c);
            }
            c if (c as u32) < 128 => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => {
                // Non-ASCII: encode UTF-8 bytes as \xHH sequences.
                let mut buf = [0u8; 4];
                let bytes = c.encode_utf8(&mut buf).as_bytes();
                for b in bytes {
                    out.push_str(&format!("\\x{:02x}", b));
                }
            }
        }
    }
    out.push_str(".mount");
    out
}

/// True when the mount helper's stderr indicates the target
/// directory is absent (ENOENT). Read by
/// `NetworkSharesRuntime::mount_cifs` to short-circuit the
/// dialect probe on a missing-directory error rather than
/// walking the full ladder and mislabelling five ENOENTs as
/// "dialect probe exhausted".
///
/// mount.cifs and mount.nfs both write a recognisable snippet
/// on ENOENT — mount.cifs typically prints
/// `Couldn't chdir to <path>: No such file or directory`; the
/// generic mount rendering is `mount: <path>: No such file or
/// directory`. Matching case-insensitively on either phrase
/// covers both helpers.
pub fn is_mount_directory_missing(stderr: &str, mount_root: &Path) -> bool {
    let root = mount_root.to_string_lossy().to_ascii_uppercase();
    stderr.lines().any(|line| {
        let l = line.to_ascii_uppercase();
        if !l.contains("NO SUCH FILE OR DIRECTORY") {
            return false;
        }
        // The ENOENT has to be about the share's own mount point.
        // `systemd-mount` writes its own ENOENT about the
        // transient unit file under /run/systemd/transient when a
        // job fails for an unrelated reason - a refused password,
        // for one. That line says nothing about the music
        // directory and must never be read as if it did.
        l.contains("CHDIR") || (!root.is_empty() && l.contains(&root))
    })
}

/// Both stderr sources for one failed mount attempt, together.
///
/// `systemd-mount` prints an opaque "Job failed" on stdout while
/// the helper's real words land in the transient unit's journal -
/// but the reverse also happens, and the two carry different
/// halves of the truth. Taking one and discarding the other is
/// how a refused password ends up hidden behind a systemd
/// bookkeeping line.
fn combine_mount_stderr(helper: &str, unit: &str) -> String {
    match (helper.trim().is_empty(), unit.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => helper.to_owned(),
        (true, false) => unit.to_owned(),
        (false, false) => format!("{helper}\n{unit}"),
    }
}

/// What a failed mount attempt actually reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MountFailureKind {
    /// The server refused the credential. Permanent: the same
    /// secret will be refused again in five minutes.
    AuthRefused,
    /// The share's own mount point is not there.
    DirectoryMissing,
    /// Anything else - the caller decides (ladder step or
    /// MountFailed).
    Other,
}

/// One classify truth for a failed mount, CIFS and NFS alike.
///
/// Reads helper stderr and unit journal **together**, and asks
/// the auth question first: when a refusal and an ENOENT are both
/// present, the refusal is the one that matters. An ENOENT about
/// the mount point clears on its own; a refused password does
/// not, and must reach `AuthenticationRefused` so the vault entry
/// is dropped rather than re-offered to a server that has already
/// rejected it.
fn classify_mount_failure(
    exit_code: Option<i32>,
    helper_stderr: &str,
    unit_stderr: &str,
    mount_root: &Path,
    is_auth_refusal: impl Fn(Option<i32>, &str) -> bool,
) -> (MountFailureKind, String) {
    let combined = combine_mount_stderr(helper_stderr, unit_stderr);
    if is_auth_refusal(exit_code, &combined) {
        return (MountFailureKind::AuthRefused, combined);
    }
    if is_mount_directory_missing(&combined, mount_root) {
        return (MountFailureKind::DirectoryMissing, combined);
    }
    (MountFailureKind::Other, combined)
}

/// True when the mount.cifs exit code + stderr fragment indicate
/// an authentication failure rather than a dialect / protocol
/// failure. Read by `NetworkSharesRuntime::mount_cifs` to
/// short-circuit the dialect probe on auth-refusal.
///
/// The canonical CIFS auth-refusal signals:
/// - Exit 13 (EACCES) — mount.cifs returns errno 13 when the
///   server refused the credential at tree-connect.
/// - `mount error(13)` — systemd-mount / mount.cifs often wrap
///   the errno in stderr while the process exit code is 32.
/// - `NT_STATUS_LOGON_FAILURE` / `NT_STATUS_ACCESS_DENIED` —
///   Samba client's stderr render of the wire-level SMB status
///   when the username / password / domain triplet is refused
///   or the identity has no share permission.
/// - `Permission denied` — the human-readable rendering
///   mount.cifs emits alongside the exit code.
pub fn is_cifs_auth_refusal(exit_code: Option<i32>, stderr: &str) -> bool {
    if exit_code == Some(13) {
        return true;
    }
    let s = stderr.to_ascii_uppercase();
    s.contains("MOUNT ERROR(13)")
        || s.contains("NT_STATUS_LOGON_FAILURE")
        || s.contains("NT_STATUS_ACCESS_DENIED")
        || s.contains("PERMISSION DENIED")
        || s.contains("STATUS_ACCOUNT_DISABLED")
        || s.contains("STATUS_LOGON_FAILURE")
        || s.contains("STATUS_ACCOUNT_LOCKED_OUT")
        || s.contains("STATUS_PASSWORD_EXPIRED")
}

/// Pure check: does this `mount.nfs` failure mean the server
/// refused the caller, rather than a condition that may clear on
/// its own?
///
/// NFS has no credential exchange the way CIFS does — the server
/// authorises by client address, export list and, under Kerberos,
/// by principal. All three are operator-side facts that do not
/// change because a retry timer fired, which is why they belong
/// with the refusals rather than with the reachable-later class.
///
/// The signals, as `mount.nfs` renders them:
/// - `access denied by server while mounting` — the export list
///   does not admit this client.
/// - `Permission denied` — same refusal, terser rendering.
/// - `RPC: Authentication error` — the RPC layer rejected the
///   caller's credential, typically under `sec=krb5`.
/// - `no permission to mount` — older servers' phrasing.
///
/// Deliberately narrow. `Connection refused`, `No route to host`
/// and timeouts are NOT here: those are exactly the case a
/// remount pass exists to recover.
pub fn is_nfs_auth_refusal(stderr: &str) -> bool {
    let s = stderr.to_ascii_uppercase();
    s.contains("ACCESS DENIED BY SERVER")
        || s.contains("PERMISSION DENIED")
        || s.contains("RPC: AUTHENTICATION ERROR")
        || s.contains("NO PERMISSION TO MOUNT")
}

/// Pure check: does `proc_mounts` contents list `mount_root` as
/// an active mount target (column 2 of `/proc/mounts`)?
///
/// Used by production (host-namespace truth via `/proc/1/mounts`)
/// and by unit tests that supply fixture contents.
pub fn is_path_mounted_in_proc_mounts(
    proc_mounts: &str,
    mount_root: &Path,
) -> bool {
    let target = mount_root.to_string_lossy();
    for line in proc_mounts.lines() {
        let mut cols = line.split_whitespace();
        let _source = match cols.next() {
            Some(s) => s,
            None => continue,
        };
        let mp = match cols.next() {
            Some(m) => m,
            None => continue,
        };
        if mp == target.as_ref() {
            return true;
        }
    }
    false
}

/// Parse the CIFS `vers=` option for `mount_root` from
/// `/proc/mounts` contents. Returns `None` when the target is
/// absent or is not a `cifs`/`smb3` fstype.
pub fn parse_cifs_version_from_proc_mounts(
    proc_mounts: &str,
    mount_root: &Path,
) -> Option<String> {
    let target = mount_root.to_string_lossy();
    for line in proc_mounts.lines() {
        let mut cols = line.split_whitespace();
        let _source = cols.next()?;
        let mp = cols.next()?;
        let fstype = cols.next()?;
        let opts = cols.next()?;
        if mp != target.as_ref() {
            continue;
        }
        if !matches!(fstype, "cifs" | "smb3") {
            continue;
        }
        for opt in opts.split(',') {
            if let Some(v) = opt.strip_prefix("vers=") {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Read host-namespace mount table. Prefer `/proc/1/mounts`
/// (PID 1 = host mount namespace where `systemd-mount` lands
/// shares per NETWORK-SOURCES-DESIGN.md §5.6.1); fall back to
/// `/proc/mounts` when `/proc/1/mounts` is unreadable.
pub fn read_host_proc_mounts() -> String {
    fs::read_to_string("/proc/1/mounts")
        .or_else(|_| fs::read_to_string("/proc/mounts"))
        .unwrap_or_default()
}

/// Production mount-point probe: true when `mount_root` is an
/// active mount target in the host mount table.
pub fn is_path_mounted(mount_root: &Path) -> bool {
    is_path_mounted_in_proc_mounts(&read_host_proc_mounts(), mount_root)
}

/// Compose the body of a `mount.cifs` credentials file. Contains
/// one `key=value` line per non-empty field, terminated with a
/// newline. Password bytes are written verbatim — mount.cifs
/// documents no escaping requirement for the credentials file
/// format, and the runtime already validates `credential_key`
/// against a strict character set.
///
/// Callers write this body to a temp file at mode 0600 and pass
/// the path via `credentials=<path>` to mount.cifs (see
/// [`build_cifs_mount_args`]).
pub fn compose_cifs_credentials_file(
    username: &str,
    password: &str,
    domain: Option<&str>,
) -> String {
    let mut body = String::new();
    body.push_str(&format!("username={username}\n"));
    body.push_str(&format!("password={password}\n"));
    if let Some(d) = domain {
        if !d.is_empty() {
            body.push_str(&format!("domain={d}\n"));
        }
    }
    body
}

/// Build the argument list for an NFS mount attempt.
///
/// Format:
///
/// ```text
/// -t nfs -o ro,soft,noauto,<operator-options>
///     <host>:<path> <mount_root>
/// ```
///
/// NFS does not use a client-side dialect probe — the kernel
/// negotiates the version with the server (typically v4 first,
/// then v3, then v2). The operator can force a version via
/// `nfsvers=N` / `vers=N` in [`ShareRecord::advanced_options`].
///
/// This function is pure and testable — no I/O, no clock, no
/// state.
pub fn build_nfs_mount_args(record: &ShareRecord) -> Vec<String> {
    let mut options: Vec<String> =
        vec!["ro".to_string(), "soft".to_string(), "noauto".to_string()];
    if !record.advanced_options.is_empty() {
        options.push(record.advanced_options.clone());
    }
    let remote = format!(
        "{host}:{path}",
        host = record.host,
        path = if record.path.starts_with('/') {
            record.path.clone()
        } else {
            format!("/{}", record.path)
        }
    );
    // systemd-mount argv shape — same rationale as
    // `build_cifs_mount_args` (host-namespace visibility).
    vec![
        "--collect".to_string(),
        format!("--type={}", FsType::Nfs.as_mount_type()),
        format!("--options={}", options.join(",")),
        remote,
        record.mount_root.to_string_lossy().into_owned(),
    ]
}

/// Build the argument list for an unmount invocation.
///
/// Format when `lazy = false`:
///
/// ```text
/// <mount_root>
/// ```
///
/// Format when `lazy = true` (CIFS busy-file safety per the
/// volumio-evo reference — the mount table clears immediately
/// and the backing state releases when the last file handle
/// closes):
///
/// ```text
/// -l <mount_root>
/// ```
///
/// `systemd-umount` accepts the flag but does not mean this by
/// it — there `-l` is `--full`. Callers decide with
/// `umount_flag_l_is_lazy`; this function only formats what it
/// is told.
pub fn build_umount_args(mount_root: &Path, lazy: bool) -> Vec<String> {
    let mut args = Vec::new();
    if lazy {
        args.push("-l".to_string());
    }
    args.push(mount_root.to_string_lossy().into_owned());
    args
}

/// USB Force parity: a real lazy detach, run as a child of
/// PID 1 so it lands in the host mount namespace.
///
/// It has to be PID 1's child rather than our own. The share
/// was attached by `systemd-mount --collect`, so the mount
/// lives in PID 1's namespace, and `evo.service` carries
/// `RestrictNamespaces=yes` — a sudo child inherits that
/// filter, so `nsenter` into `/proc/1/ns/mnt` is EPERM at
/// `setns` and never reaches the umount at all. `systemd-run`
/// asks PID 1 to run it instead, which is the same bus the
/// mount side already uses.
///
/// `--wait` so the caller learns the outcome; `--collect` so a
/// failed transient unit does not linger; `--pipe` so its
/// stderr comes back as ours. `-i` keeps util-linux from
/// handing off to a `umount.<type>` helper inside the
/// transient unit.
///
/// Never names `systemd-umount`: `-l` is a lazy detach to
/// util-linux `umount` and `--full` to systemd-umount. No FUSE
/// arm here — CIFS and NFS are kernel filesystems, unlike the
/// fuseblk volumes `storage.usb` also has to handle.
///
/// Callers prefix `sudo -n` when the service is sudo-wrapped.
pub fn build_force_detach_argv(mount_root: &Path) -> Vec<String> {
    vec![
        "/usr/bin/systemd-run".to_string(),
        "--quiet".to_string(),
        "--wait".to_string(),
        "--collect".to_string(),
        "--pipe".to_string(),
        "--working-directory=/".to_string(),
        "--".to_string(),
        "/bin/umount".to_string(),
        "-i".to_string(),
        "-l".to_string(),
        mount_root.to_string_lossy().into_owned(),
    ]
}

/// Parse `/proc/mounts` contents for the NFS version negotiated
/// for a given mount root. Returns the value of the `vers=` or
/// `nfsvers=` option in the mount's option list, or `None` when
/// the mount root is not present or neither option is set.
///
/// Pure over its input so tests supply the file contents
/// directly without touching the filesystem.
pub fn parse_nfs_version_from_proc_mounts(
    proc_mounts: &str,
    mount_root: &Path,
) -> Option<String> {
    let target = mount_root.to_string_lossy();
    for line in proc_mounts.lines() {
        // /proc/mounts columns: source target fstype options
        // freq passno — whitespace-separated.
        let mut cols = line.split_whitespace();
        let _source = cols.next()?;
        let mp = cols.next()?;
        let fstype = cols.next()?;
        let opts = cols.next()?;
        if mp != target {
            continue;
        }
        // Only inspect NFS-family fstypes so a coincidentally-
        // matching bind-mount doesn't confuse the parser.
        if !matches!(fstype, "nfs" | "nfs4") {
            continue;
        }
        for opt in opts.split(',') {
            if let Some(v) = opt.strip_prefix("vers=") {
                return Some(v.to_string());
            }
            if let Some(v) = opt.strip_prefix("nfsvers=") {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// One share advertised by a discovered NAS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredShare {
    /// Share name (the string operators pick when adding).
    pub name: String,
    /// Optional operator-visible comment field from the SMB
    /// server's share advertisement. `None` when the server
    /// left it blank.
    #[serde(default)]
    pub comment: Option<String>,
}

/// One NAS device discovered on the LAN.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredNas {
    /// NetBIOS / mDNS name (operator-visible in the UI).
    pub name: String,
    /// Resolved IPv4 address.
    pub ip: String,
    /// Highest CIFS dialect the NAS advertised in the discovery
    /// probe. Operator UI can render this as a compatibility
    /// hint before the operator adds a share; `None` when
    /// smbclient did not print a `negotiated dialect[...]` line
    /// (some legacy NAS firmwares).
    #[serde(default)]
    pub advertised_dialect: Option<String>,
    /// Shares the NAS advertises on the discovery listing.
    #[serde(default)]
    pub shares: Vec<DiscoveredShare>,
    /// `cifs` for an SMB advertisement, `nfs` for an NFS one.
    /// Absent on older payloads, which are SMB.
    #[serde(default = "default_discovered_fstype")]
    pub fstype: String,
}

fn default_discovered_fstype() -> String {
    "cifs".to_string()
}

/// Parse `avahi-browse -atrk _smb._tcp` stdout into a list of
/// `(name, ip)` pairs. avahi-browse emits `=;<if>;<proto>;<name>;
/// <type>;<domain>;<host>;<addr>;<port>;<txt>` lines; only the
/// `=` (resolved) lines carry a stable address.
///
/// Duplicate entries (same IP surfacing on multiple interfaces)
/// are collapsed to the first-seen name/ip pair.
///
/// Pure over the input; unit-testable without avahi installed.
/// Filter self-references out of a parsed avahi-browse hit list.
///
/// The sibling `org.evoframework.network.smb-server` plugin
/// advertises `_smb._tcp` on the local host, so the discovery
/// sweep observes the local device as a NAS. The operator never
/// wants to add their own device; the filter drops:
///
/// 1. Loopback IPs (`127.0.0.1` and `::1`) — universally.
/// 2. Entries whose `name` matches the local hostname (read from
///    `/proc/sys/kernel/hostname`), case-insensitive.
///
/// Both checks combine — an entry passes the filter only when
/// neither matches. Non-Linux hosts (no `/proc/sys/kernel/hostname`)
/// fall through with only the loopback filter applied; that's the
/// honest degradation on platforms without the same identity
/// convention.
///
/// See NETWORK-SOURCES-DESIGN.md §5.6.6.
pub fn filter_self_out(hits: Vec<(String, String)>) -> Vec<(String, String)> {
    let local_hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    hits.into_iter()
        .filter(|(name, ip)| {
            if ip == "127.0.0.1" || ip == "::1" {
                return false;
            }
            if let Some(h) = local_hostname.as_deref() {
                if name.to_ascii_lowercase() == h {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// Parse `avahi-browse -trkp _smb._tcp` stdout into `(name, ip)`
/// hits. Each `=` prefixed record contains the resolved service
/// name and address; other lines (`+` announcements, `#` comments)
/// are skipped.
pub fn parse_avahi_browse_output(stdout: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in stdout.lines() {
        if !line.starts_with('=') {
            continue;
        }
        let cols: Vec<&str> = line.split(';').collect();
        // Column layout per avahi-browse -p:
        // [0]="="  [1]=iface  [2]=proto  [3]=name  [4]=type
        // [5]=domain  [6]=host  [7]=addr  [8]=port  [9]=txt
        if cols.len() < 8 {
            continue;
        }
        let name = cols[3].trim();
        let addr = cols[7].trim();
        if name.is_empty() || addr.is_empty() {
            continue;
        }
        // Skip IPv6 for now — the design's mount surface targets
        // IPv4 host strings. IPv6 addresses land in a follow-on
        // extension when the mount runtime learns to bracket
        // them.
        if addr.contains(':') {
            continue;
        }
        // Collapse duplicates.
        if !out.iter().any(|(_, ip)| ip == addr) {
            out.push((name.to_string(), addr.to_string()));
        }
    }
    out
}

/// Parse `smbclient -L <ip>` stdout for the share listing.
/// The listing includes `Sharename  Type  Comment` header rows
/// followed by `<name>  <type>  <comment>` rows for each share.
/// Only rows whose `Type` column is `Disk` become
/// [`DiscoveredShare`] entries; IPC$ and printer shares are
/// skipped.
///
/// Pure over the input; unit-testable without smbclient
/// installed.
pub fn parse_smbclient_disk_lines(stdout: &str) -> Vec<DiscoveredShare> {
    let mut out = Vec::new();
    let mut in_share_list = false;
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Sharename") {
            in_share_list = true;
            continue;
        }
        if in_share_list && trimmed.is_empty() {
            // End of share list block.
            break;
        }
        if !in_share_list {
            continue;
        }
        // Skip the header separator (dashes).
        if trimmed.starts_with('-') {
            continue;
        }
        // Columns are whitespace-separated with runs of spaces
        // padding out fixed-width columns; the comment column
        // may itself contain spaces. Consume the first two
        // whitespace-delimited tokens then keep the remainder as
        // the comment.
        let mut rest = trimmed;
        let name = {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let (n, r) = rest.split_at(end);
            rest = r.trim_start();
            n
        };
        let ty = {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let (t, r) = rest.split_at(end);
            rest = r.trim_start();
            t
        };
        let comment = if rest.is_empty() {
            None
        } else {
            Some(rest.trim_end().to_string())
        };
        if name.is_empty() || ty != "Disk" {
            continue;
        }
        // Skip administrative shares (IPC$, printer$, etc.) —
        // the ty check already excludes non-Disk, but hidden
        // Disk shares that end with '$' are per-convention
        // administrative and not what music-directory operators
        // expect.
        if name.ends_with('$') {
            continue;
        }
        out.push(DiscoveredShare {
            name: name.to_string(),
            comment: comment.filter(|s| !s.is_empty()),
        });
    }
    out
}

/// Extract the negotiated CIFS dialect from smbclient stderr.
/// The debug output at level 4 emits lines like
/// `negotiated dialect[SMB3_11] against server`; this parser
/// returns the bracketed value.
pub fn parse_smbclient_dialect(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        if let Some(rest) = line.split_once("negotiated dialect[") {
            if let Some(end) = rest.1.find(']') {
                let val = &rest.1[..end];
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

/// Build the argv for `avahi-browse -trkp _smb._tcp`. The `-t`
/// flag makes browse terminate after enumerating (rather than
/// running indefinitely); `-r` resolves each hit to an address;
/// `-k` disables the `dbus` startup dance so it works on hosts
/// without a session bus; `-p` forces the parseable output
/// format [`parse_avahi_browse_output`] expects.
///
/// The `-a` (all services) flag is NOT included: it is mutually
/// exclusive with an explicit service type, and avahi-browse
/// exits with `Too many arguments` when both are supplied. The
/// prior `-atrkp _smb._tcp` invocation caused every discovery
/// sweep to error out at argument-parse time; the background
/// refresh task swallowed the error and republished nothing, so
/// the operator UI saw a permanent empty discovered list. The
/// argument-parse contract is now validated in unit tests
/// against the exact avahi-browse usage error message.
pub fn build_avahi_browse_args() -> Vec<String> {
    build_avahi_browse_args_for("_smb._tcp")
}

/// Same argv shape as [`build_avahi_browse_args`], for NFS
/// servers advertising `_nfs._tcp`.
pub fn build_avahi_browse_args_for(service: &str) -> Vec<String> {
    vec!["-trkp".to_string(), service.to_string()]
}

/// `showmount -e <ip>` lists the exports an NFS server offers.
pub fn build_showmount_args(ip: &str) -> Vec<String> {
    vec!["-e".to_string(), ip.to_string()]
}

/// Parse `showmount -e` stdout. Each export is a line whose
/// first token is an absolute path. Header lines are skipped.
pub fn parse_showmount_exports(stdout: &str) -> Vec<DiscoveredShare> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = trimmed.split_whitespace().next().unwrap_or("");
        if !path.starts_with('/') {
            continue;
        }
        if out.iter().any(|s: &DiscoveredShare| s.name == path) {
            continue;
        }
        out.push(DiscoveredShare {
            name: path.to_string(),
            comment: None,
        });
    }
    out
}

/// Build the argv for `smbclient -N -L <ip> -m SMB3_11
/// --debuglevel=4`. The `--debuglevel=4` is required to make
/// smbclient print the `negotiated dialect[...]` marker that
/// [`parse_smbclient_dialect`] extracts.
pub fn build_smbclient_list_args(ip: &str) -> Vec<String> {
    vec![
        "-N".to_string(),
        "-L".to_string(),
        ip.to_string(),
        "-m".to_string(),
        "SMB3_11".to_string(),
        "--debuglevel=4".to_string(),
    ]
}

// --------------------------------------------------------------
// Subject-publisher substrate (Ship 2f)
// --------------------------------------------------------------
//
// Three subject types back the operator surface declared in
// `docs/engineering/SHARES-OPERATOR-WIDGETS.md`:
//
// * `system_network_shares_configured` — singleton per node;
//   republished on every add / edit / remove.
// * `system_network_shares_discovered` — singleton per node;
//   republished on every discovery.refresh.
// * `network_share_state` — one instance per share_id;
//   announced on add, retracted on remove, updated on every
//   mount / unmount transition.
//
// Subject types use snake_case (dot-in-name is reserved for the
// shelf-path in the catalogue schema; the runtime subject-type
// string is snake_case per the substrate convention).

/// Snake-case subject type for the configured-shares singleton.
pub const CONFIGURED_SUBJECT_TYPE: &str = "system_network_shares_configured";

/// Snake-case subject type for the discovered-NAS singleton.
pub const DISCOVERED_SUBJECT_TYPE: &str = "system_network_shares_discovered";

/// Snake-case subject type for the per-share state subject.
pub const SHARE_STATE_SUBJECT_TYPE: &str = "network_share_state";

/// Addressing scheme for the configured-shares singleton.
pub const CONFIGURED_SUBJECT_SCHEME: &str = "evo.network.shares.configured";

/// Addressing scheme for the discovered-NAS singleton.
pub const DISCOVERED_SUBJECT_SCHEME: &str = "evo.network.shares.discovered";

/// Addressing scheme for the per-share state subject. Each
/// share instance addresses under this scheme with its
/// [`ShareId`] as the addressing value.
pub const SHARE_STATE_SUBJECT_SCHEME: &str = "evo.network.share.state";

/// Addressing scheme for the share-events ring singleton.
pub const SHARE_EVENTS_SUBJECT_SCHEME: &str = "evo.network.shares.events";

/// Fixed addressing value for singleton subjects.
pub const SINGLETON_ADDRESSING_VALUE: &str = "local";

/// Compose the singleton addressing for the configured-shares
/// subject instance.
pub fn configured_singleton_addressing() -> ExternalAddressing {
    ExternalAddressing {
        scheme: CONFIGURED_SUBJECT_SCHEME.to_string(),
        value: SINGLETON_ADDRESSING_VALUE.to_string(),
    }
}

/// Compose the singleton addressing for the discovered-NAS
/// subject instance.
pub fn discovered_singleton_addressing() -> ExternalAddressing {
    ExternalAddressing {
        scheme: DISCOVERED_SUBJECT_SCHEME.to_string(),
        value: SINGLETON_ADDRESSING_VALUE.to_string(),
    }
}

/// Compose the addressing for a per-share state subject
/// instance.
pub fn share_state_addressing(share_id: &ShareId) -> ExternalAddressing {
    ExternalAddressing {
        scheme: SHARE_STATE_SUBJECT_SCHEME.to_string(),
        value: share_id.0.clone(),
    }
}

/// Compose the singleton addressing for the share-events ring
/// subject instance.
pub fn share_events_singleton_addressing() -> ExternalAddressing {
    ExternalAddressing {
        scheme: SHARE_EVENTS_SUBJECT_SCHEME.to_string(),
        value: SINGLETON_ADDRESSING_VALUE.to_string(),
    }
}

/// Wire-shape envelope carried on every republish of the
/// `system_network_shares_configured` subject. Full-snapshot on
/// each transition — no delta protocol — consumers reconcile
/// off the current envelope.
#[derive(Debug, Clone, Serialize)]
pub struct ConfiguredSharesEnvelope {
    /// Configured share records, in creation order.
    pub shares: Vec<ShareRecord>,
    /// Wall-clock time this envelope was composed.
    pub last_update_at: SystemTime,
}

/// Wire-shape envelope carried on every republish of the
/// `system_network_shares_discovered` subject.
#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredNasEnvelope {
    /// Discovered NAS entries, in discovery order.
    pub nas: Vec<DiscoveredNas>,
    /// Wall-clock time of the last completed refresh.
    pub last_refresh_at: SystemTime,
}

/// Wire-shape envelope carried on every republish of a
/// `network_share_state` subject instance.
#[derive(Debug, Clone, Serialize)]
pub struct ShareStateEnvelope {
    /// The share this envelope describes.
    pub share_id: ShareId,
    /// Operator-set alias (echoed from the record for widget
    /// convenience so the state panel can label itself without a
    /// separate lookup).
    pub alias: String,
    /// Current mount state.
    pub state: MountState,
    /// Operator-facing failure reason when `state == Failed`.
    /// Absent otherwise.
    pub reason: Option<String>,
    /// Negotiated dialect (CIFS) or `nfsvers=..` value (NFS)
    /// while `state == Mounted`. Absent otherwise.
    pub negotiated_vers: Option<String>,
    /// Wall-clock millis (UNIX epoch) of the last transition
    /// into the current state.
    pub last_transition_at_ms: u64,
}

/// Per-share runtime state entry backing the `network_share_state`
/// subject.
#[derive(Debug, Clone)]
struct ShareStateEntry {
    alias: String,
    state: MountState,
    reason: Option<String>,
    /// Set alongside a failure so the remount pass can tell a
    /// NAS that was still booting from a password that is wrong.
    /// `None` for every non-failure state.
    failure_class: Option<FailureClass>,
    negotiated_vers: Option<String>,
    /// The operator forced this share off and has not asked for
    /// it back.
    ///
    /// A forced detach lands Unmounted with no failure class,
    /// which is exactly the shape [`NetworkSharesRuntime::
    /// remount_retry_pass`] retries. Without this the next
    /// cadence tick re-mounts the share the operator just
    /// detached. Cleared by any mount the operator asks for.
    ///
    /// Set by the `network.share.unmount` verb — Disconnect and
    /// Force alike, because both are the operator saying the
    /// same thing. Not set by the edit cycle's internal
    /// unmount, which is followed by a re-mount.
    operator_detached: bool,
    last_transition_at_ms: u64,
}

impl ShareStateEntry {
    fn to_envelope(&self, share_id: &ShareId) -> ShareStateEnvelope {
        ShareStateEnvelope {
            share_id: share_id.clone(),
            alias: self.alias.clone(),
            state: self.state,
            reason: self.reason.clone(),
            negotiated_vers: self.negotiated_vers.clone(),
            last_transition_at_ms: self.last_transition_at_ms,
        }
    }
}

/// Publisher slot — populated by
/// [`NetworkSharesRuntime::attach_subject_publisher`].
struct SharesPublisher {
    announcer: Arc<dyn SubjectAnnouncer>,
}

/// Reference implementation of [`NetworkSharesHandle`] backed
/// by a TOML file at `<state_dir>/network_shares.toml`.
///
/// Concurrency: state lives behind a Tokio [`Mutex`] so
/// concurrent operator UI calls serialise safely at the write
/// boundary. The primitive is `Send + Sync` and can be shared
/// across every async task in the steward via [`Arc`].
///
/// Persistence: every mutating method writes to disk before
/// releasing the mutex. A crash after mutex-release but before
/// the caller observes the return is safe — the write has
/// landed atomically.
///
/// Subjects: when a [`SubjectAnnouncer`] has been attached via
/// [`Self::attach_subject_publisher`], the runtime republishes
/// `system_network_shares_configured` on every CRUD transition
/// and on every Mounted / Unmounted transition (the library
/// re-probes that tick so Browse goes Online and the first
/// index starts without a hand Wake), `system_network_shares_discovered`
/// on every discovery refresh, and one `network_share_state`
/// per share on every mount / unmount transition. Republish
/// failures are fire-and-forget (logged at debug); the next
/// transition's envelope carries ground truth.
pub struct NetworkSharesRuntime {
    inner: Arc<Mutex<NetworkSharesInner>>,
    executor: Arc<dyn MountExecutor>,
    credentials: Arc<dyn CredentialFetcher>,
    /// Read+write credential store. Some when the plugin was
    /// wired with a store that supports `store_password` (the
    /// production path via [`FileCredentialStore`]); None in
    /// legacy fixtures that only supply a read-side fetcher.
    /// When None, a password supplied on the Add / Edit dialog
    /// has nowhere to be stocked, and any UserPassword mount
    /// attempt reaches the mount helper with whatever the
    /// fetcher returns (typically None → operator sees the
    /// honest "credential vault has no entry" error).
    credential_store: Option<Arc<dyn CredentialStore>>,
    mount_program: String,
    /// Args prepended to every mount invocation, ahead of the
    /// generated `-t / -o` argv. Empty when the plugin's service
    /// identity is root (invocation is `mount ...` directly);
    /// `["-n", "/bin/mount"]` when non-root and the sudoers
    /// drop-in permits `sudo -n /bin/mount ...`. Set at
    /// production wiring time from the effective UID.
    mount_wrapper_args: Vec<String>,
    umount_program: String,
    /// Same shape as `mount_wrapper_args` for `umount`.
    umount_wrapper_args: Vec<String>,
    mount_timeout_ms: u64,
    avahi_browse_program: String,
    showmount_program: String,
    avahi_browse_timeout_ms: u64,
    smbclient_program: String,
    smbclient_timeout_ms: u64,
    discovered: Arc<Mutex<Vec<DiscoveredNas>>>,
    share_states: Arc<Mutex<HashMap<ShareId, ShareStateEntry>>>,
    publisher: StdMutex<Option<SharesPublisher>>,
    now_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// Mount-point probe. Production uses [`is_path_mounted`]
    /// (host `/proc/1/mounts`); tests inject a fixture so unit
    /// suites never touch the real mount table. Decides whether
    /// `mount_share` adopts an already-active host mount instead
    /// of re-running the dialect probe.
    mount_point_check: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    /// Names what is holding a mount point when an unmount is
    /// refused. Production shells out to `fuser`; tests inject
    /// a fixture. Consulted only on an EBUSY, so the common
    /// path forks nothing.
    holder_probe: HolderProbe,
    /// Asks whether a share host answers on its service port.
    /// Production opens a short-timeout TCP connection; tests
    /// inject a fixture so unit suites never touch a socket.
    /// Consulted before any mount work, so an absent server costs
    /// one refused connection instead of a full dialect ladder.
    host_reachable: HostReachableProbe,
    /// Asks whether the device has L3. `None` means no gate is
    /// installed and boot-mount proceeds immediately, which is
    /// the behaviour a runtime built without one has always had.
    l3_gate: Option<L3Gate>,
    /// How long boot-mount waits for L3 before giving up.
    l3_wait_ms: u64,
    /// Set once the boot sweep has attempted every share or given
    /// up waiting for L3. Until then the short poll leaves shares
    /// with no recorded failure to the sweep, which attempts each
    /// of them in turn.
    boot_sweep_done: std::sync::atomic::AtomicBool,
    /// Bounded ring of the most recent share-lifecycle events
    /// (mount / unmount / mount-failed / unmount-failed).
    /// Published as the `network_share_events` singleton on
    /// every push so a status pane can render "what just
    /// happened" without polling per-share state. Capacity is
    /// [`SHARE_EVENTS_RING_CAPACITY`]; older events roll off
    /// as new events land. `StdMutex` (blocking) chosen to
    /// match the `publisher` slot — pushes are trivial and
    /// hold the mutex for nanoseconds; no tokio primitive
    /// needed.
    share_events_ring: Arc<StdMutex<std::collections::VecDeque<ShareEvent>>>,
}

impl std::fmt::Debug for NetworkSharesRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkSharesRuntime").finish()
    }
}

struct NetworkSharesInner {
    state: NetworkSharesState,
    path: PathBuf,
}

impl NetworkSharesRuntime {
    /// Construct a runtime backed by `<state_dir>/network_shares.toml`.
    /// The file is loaded if it exists; a missing file yields
    /// [`NetworkSharesState::empty`] (fresh-install path).
    /// Uses [`SubprocessMountExecutor`] +
    /// [`NoCredentialFetcher`] + `/bin/mount` + the default
    /// [`DEFAULT_MOUNT_TIMEOUT_MS`] deadline. For testing or
    /// vendor-distribution wiring, use
    /// [`NetworkSharesRuntime::builder`] to swap components.
    pub fn open(state_dir: &Path) -> Result<Self, SharesStateError> {
        let path = state_dir.join(NETWORK_SHARES_FILE);
        let state = NetworkSharesState::load(&path)?;
        let share_states = seed_share_states(&state, default_now_ms());
        Ok(Self {
            inner: Arc::new(Mutex::new(NetworkSharesInner { state, path })),
            executor: Arc::new(SubprocessMountExecutor),
            credentials: Arc::new(NoCredentialFetcher),
            credential_store: None,
            mount_program: "/bin/mount".to_string(),
            mount_wrapper_args: Vec::new(),
            umount_program: "/bin/umount".to_string(),
            umount_wrapper_args: Vec::new(),
            mount_timeout_ms: DEFAULT_MOUNT_TIMEOUT_MS,
            avahi_browse_program: "/usr/bin/avahi-browse".to_string(),
            avahi_browse_timeout_ms: DEFAULT_AVAHI_BROWSE_TIMEOUT_MS,
            smbclient_program: "/usr/bin/smbclient".to_string(),
            smbclient_timeout_ms: DEFAULT_SMBCLIENT_TIMEOUT_MS,
            showmount_program: "/usr/sbin/showmount".to_string(),
            discovered: Arc::new(Mutex::new(Vec::new())),
            share_states: Arc::new(Mutex::new(share_states)),
            publisher: StdMutex::new(None),
            now_fn: Arc::new(default_now_ms),
            mount_point_check: Arc::new(|p: &Path| is_path_mounted(p)),
            holder_probe: Arc::new(fuser_holders_blocking),
            host_reachable: Arc::new(|_: &str, _: u16| true),
            l3_gate: None,
            l3_wait_ms: DEFAULT_L3_WAIT_MS,
            boot_sweep_done: std::sync::atomic::AtomicBool::new(false),
            share_events_ring: Arc::new(StdMutex::new(
                std::collections::VecDeque::with_capacity(
                    SHARE_EVENTS_RING_CAPACITY,
                ),
            )),
        })
    }

    /// Start a builder for constructing a runtime with custom
    /// executor / credential fetcher / credential store / mount
    /// program / timeout / clock.
    pub fn builder(
        state_dir: &Path,
    ) -> Result<NetworkSharesRuntimeBuilder, SharesStateError> {
        let path = state_dir.join(NETWORK_SHARES_FILE);
        let state = NetworkSharesState::load(&path)?;
        Ok(NetworkSharesRuntimeBuilder {
            state,
            path,
            executor: None,
            credentials: None,
            host_reachable: None,
            credential_store: None,
            mount_program: None,
            mount_wrapper_args: None,
            umount_program: None,
            umount_wrapper_args: None,
            mount_timeout_ms: None,
            avahi_browse_program: None,
            avahi_browse_timeout_ms: None,
            smbclient_program: None,
            smbclient_timeout_ms: None,
            showmount_program: None,
            now_fn: None,
            mount_point_check: None,
            holder_probe: None,
            l3_gate: None,
            l3_wait_ms: None,
        })
    }

    /// Test / fixture constructor that installs a caller-supplied
    /// initial state at a caller-supplied path with default
    /// executor / credentials. Not part of the public production
    /// surface — the production path is
    /// [`NetworkSharesRuntime::open`].
    #[cfg(test)]
    pub fn from_state(state: NetworkSharesState, path: PathBuf) -> Self {
        let share_states = seed_share_states(&state, default_now_ms());
        Self {
            inner: Arc::new(Mutex::new(NetworkSharesInner { state, path })),
            executor: Arc::new(SubprocessMountExecutor),
            credentials: Arc::new(NoCredentialFetcher),
            credential_store: None,
            mount_program: "/bin/mount".to_string(),
            mount_wrapper_args: Vec::new(),
            umount_program: "/bin/umount".to_string(),
            umount_wrapper_args: Vec::new(),
            mount_timeout_ms: DEFAULT_MOUNT_TIMEOUT_MS,
            avahi_browse_program: "/usr/bin/avahi-browse".to_string(),
            avahi_browse_timeout_ms: DEFAULT_AVAHI_BROWSE_TIMEOUT_MS,
            smbclient_program: "/usr/bin/smbclient".to_string(),
            smbclient_timeout_ms: DEFAULT_SMBCLIENT_TIMEOUT_MS,
            showmount_program: "/usr/sbin/showmount".to_string(),
            discovered: Arc::new(Mutex::new(Vec::new())),
            share_states: Arc::new(Mutex::new(share_states)),
            publisher: StdMutex::new(None),
            now_fn: Arc::new(default_now_ms),
            // Test fixtures default to "never mounted" so unit
            // suites cannot accidentally adopt a host mount from
            // the machine running `cargo test`.
            mount_point_check: Arc::new(|_: &Path| false),
            holder_probe: Arc::new(fuser_holders_blocking),
            host_reachable: Arc::new(|_: &str, _: u16| true),
            l3_gate: None,
            l3_wait_ms: DEFAULT_L3_WAIT_MS,
            boot_sweep_done: std::sync::atomic::AtomicBool::new(false),
            share_events_ring: Arc::new(StdMutex::new(
                std::collections::VecDeque::with_capacity(
                    SHARE_EVENTS_RING_CAPACITY,
                ),
            )),
        }
    }

    /// Stock a password the operator typed on the Add / Edit
    /// dialog. This is the only way a secret enters the vault:
    /// the plugin raises no password card. Empty / absent is a
    /// no-op, so Guest and KeyFile records pass through
    /// untouched. The secret is never written onto the share
    /// record.
    async fn stock_supplied_password(
        &self,
        credentials: &Credentials,
        password: Option<&str>,
    ) -> Result<(), String> {
        let Some(password) = password.filter(|p| !p.is_empty()) else {
            return Ok(());
        };
        let Credentials::UserPassword { credential_key, .. } = credentials
        else {
            return Ok(());
        };
        let Some(store) = self.credential_store.as_ref() else {
            return Err("credential store is not wired".to_string());
        };
        store
            .store_password(credential_key, password.as_bytes())
            .await
            .map_err(|e| format!("{e}"))
    }

    /// Ensure the credential vault already carries an entry for
    /// the record's `credential_key`. Guest / KeyFile shares
    /// short-circuit to `Ok(())` — they carry no vault
    /// dependency.
    ///
    /// Raises nothing. This used to open a password card when
    /// the vault was empty, so a share with no stored secret
    /// asked for one on Connect, on boot remount, and on every
    /// restart after an overlay — a card the operator never
    /// gestured for, on a path with no dialog to answer it in.
    /// The secret belongs to Add and Edit, which stock the
    /// vault; mounting only ever spends what is already there.
    ///
    /// Returns:
    /// - `Ok(())` — the vault carries the entry.
    /// - `Err(MountError::CredentialMissing)` — it does not.
    ///   The caller leaves the share Unmounted and says what is
    ///   missing. The class is Permanent, so the remount
    ///   cadence does not re-ask every five minutes for
    ///   something no amount of waiting supplies.
    /// - `Err(MountError::CredentialStoreUnavailable)` — the
    ///   record needs a password but the runtime was wired
    ///   without a credential store (legacy path).
    ///
    /// Called by `network.share.add` and `network.share.mount`
    /// before dispatching the mount helper.
    pub async fn ensure_credential_stocked(
        &self,
        record: &ShareRecord,
    ) -> Result<(), MountError> {
        let Credentials::UserPassword { credential_key, .. } =
            &record.credentials
        else {
            return Ok(());
        };
        if self
            .credentials
            .fetch_password(credential_key)
            .await
            .is_some()
        {
            return Ok(());
        }
        if self.credential_store.is_none() {
            return Err(MountError::CredentialStoreUnavailable);
        }
        Err(MountError::CredentialMissing {
            key: credential_key.clone(),
        })
    }
}

/// Fire-and-forget MPD library update for a single path via
/// `/usr/bin/mpc update <path>`. Runs as a spawned blocking task
/// so a hung mpc (framework does not wait) does not block the
/// caller. Failures log at debug — an operator's next mount /
/// manual update cycles the state; this is a convenience trigger,
/// not a durability guarantee. Called from `remove_share` so a
/// removed share's entries are pruned from MPD's database in the
/// same operation, keeping a removed share from lingering in the
/// library view.
fn trigger_mpd_update_best_effort(mount_root: &std::path::Path) {
    if mount_root.as_os_str().is_empty() {
        return;
    }
    // Same rule: `mpc update` addresses MPD's database, so an
    // absolute path is refused and prunes nothing.
    let Some(path_arg) = mpd_relative_mount_prefix(mount_root) else {
        return;
    };
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new("/usr/bin/mpc")
            .arg("update")
            .arg(&path_arg)
            .output();
        match output {
            Ok(o) if o.status.success() => {
                tracing::info!(
                    path = %path_arg,
                    "mpc update dispatched after share removal"
                );
            }
            Ok(o) => {
                tracing::debug!(
                    path = %path_arg,
                    exit_code = ?o.status.code(),
                    stderr = %String::from_utf8_lossy(&o.stderr),
                    "mpc update returned non-zero after share removal"
                );
            }
            Err(e) => {
                tracing::debug!(
                    path = %path_arg,
                    error = %e,
                    "mpc update dispatch failed after share removal"
                );
            }
        }
    });
}

/// The path MPD knows this mount by.
///
/// MPD addresses everything relative to its `music_directory`;
/// it never speaks absolute filesystem paths, and handing it one
/// is the `Bad URI` class. `mpc status --format %file%` and
/// `mpc playlist` therefore print `NAS/<alias>/track.flac`, not
/// `/var/lib/evo/music/NAS/<alias>/track.flac`, and `mpc update`
/// wants the same shape.
///
/// [`NAS_MOUNT_ROOT`] is that music directory plus one segment,
/// so its parent is the music directory and stripping it yields
/// exactly what MPD is holding.
///
/// `None` for a mount outside the NAS root: MPD cannot address
/// it, so there is nothing of it to stop or prune.
fn mpd_relative_mount_prefix(mount_root: &std::path::Path) -> Option<String> {
    let music_directory = std::path::Path::new(NAS_MOUNT_ROOT).parent()?;
    let rel = mount_root.strip_prefix(music_directory).ok()?;
    let rel = rel.to_string_lossy();
    if rel.is_empty() {
        return None;
    }
    Some(rel.into_owned())
}

/// The binary an unmount invocation actually reaches.
///
/// Under sudo wrapping the runtime's `umount_program` is
/// `sudo` and the real unmount binary is the last wrapper
/// argument (`["-n", "/usr/bin/systemd-umount"]`). Deciding
/// anything from `umount_program` alone therefore reads "not
/// systemd" for exactly the configuration production runs
/// under a non-root service identity.
fn effective_umount_program<'a>(
    umount_program: &'a str,
    umount_wrapper_args: &'a [String],
) -> &'a str {
    umount_wrapper_args
        .last()
        .map(String::as_str)
        .unwrap_or(umount_program)
}

/// Whether `-l` means "lazy detach" to this program.
///
/// It does to util-linux's `umount`. It does **not** to
/// `systemd-umount`, where `-l` is the short form of `--full`,
/// "do not ellipsize output" — verified against
/// `systemd-mount --help` on systemd 255. The unmount there is
/// exactly as synchronous either way, so a `-l` sent to
/// `systemd-umount` bought nothing while reading, at both call
/// sites and in `storage.usb`'s wrapper, as a busy-file safety
/// net that was never in place. Send the flag only where the
/// name is true.
fn umount_flag_l_is_lazy(effective_umount_program: &str) -> bool {
    Path::new(effective_umount_program)
        .file_name()
        .map(|n| n != "systemd-umount")
        .unwrap_or(true)
}

/// Whether this umount stderr is the kernel saying "still in
/// use".
///
/// util-linux says `target is busy`; systemd renders the same
/// EBUSY as `Device or resource busy`. Both are the same
/// refusal and both must classify as one. Mirrors the wording
/// set `storage.usb`'s wrapper matches on.
fn is_busy_stderr(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("target is busy")
        || s.contains("device is busy")
        || s.contains("device or resource busy")
}

/// Whether this umount stderr is systemd's opaque job failure.
///
/// `systemd-umount` reports the kernel's EBUSY as
/// `Job failed. See "journalctl -xe" for details.` with no mention
/// of the cause. On its own that wording proves nothing; callers
/// pair it with the mount still being present.
fn is_opaque_job_failure(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("job failed")
}

/// Best-effort `fuser -m` enumeration of what holds the mount,
/// as `"<pid>:<comm>"`.
///
/// Empty when `fuser` is absent, the mount is not held, or the
/// output cannot be parsed — the refusal is still a refusal,
/// it just cannot name anyone. Same shape and same
/// best-effort posture as `storage.usb`'s holder list, so the
/// glass renders one thing for both removals.
///
/// Unprivileged `fuser` can only name holders whose `/proc`
/// entries this identity may read, so a root-owned holder may
/// be missed. Naming it would need a sudoers entry for `fuser`,
/// which this plugin does not ship and must not add. An empty
/// list therefore means "nobody we can see", never "nobody".
fn fuser_holders_blocking(mount_root: &Path) -> Vec<String> {
    if mount_root.as_os_str().is_empty() {
        return Vec::new();
    }
    let out = std::process::Command::new("fuser")
        .arg("-m")
        .arg(mount_root)
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    // fuser prints pids to stderr, whitespace separated.
    let text = String::from_utf8_lossy(&out.stderr).to_string();
    let mut held = Vec::new();
    for tok in text.split_whitespace() {
        let Ok(pid) = tok.parse::<u32>() else {
            continue;
        };
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if comm.is_empty() {
            held.push(pid.to_string());
        } else {
            held.push(format!("{pid}:{comm}"));
        }
    }
    held
}

/// How long to let an in-flight MPD database update finish
/// before unmounting anyway.
///
/// A database walk under the share is an open directory, and an
/// open directory is EBUSY — a third holder, after the playing
/// file and the queue, and one no `mpc` command can cancel: the
/// protocol has no "stop updating". The only lever is to wait
/// for it, and a successful unmount publishes
/// `trigger_mpd_update_best_effort`, so the update a Disconnect
/// meets is routinely the one the previous action started.
///
/// Five seconds covers that tail without holding the operator
/// behind a full library scan. Past it the unmount is attempted
/// regardless, and an EBUSY comes back classified with `mpd`
/// named in the holders — an honest refusal beats a spinner.
const MPD_UPDATE_SETTLE_TIMEOUT_MS: u64 = 5_000;

/// Gap between `mpc status` probes while waiting for the
/// database update above to finish.
const MPD_UPDATE_POLL_INTERVAL_MS: u64 = 200;

/// Whether `mpc status` output says a database update is
/// running.
///
/// mpc renders that as an `Updating DB (#<job>) ...` line, and
/// prints it on no other occasion. Pure over its input so the
/// pin does not need an MPD.
fn mpd_status_is_updating(status_stdout: &str) -> bool {
    status_stdout.to_ascii_lowercase().contains("updating db")
}

/// Block until MPD reports no database update in flight, or
/// until [`MPD_UPDATE_SETTLE_TIMEOUT_MS`] elapses.
///
/// Returns whether the database went idle. A missing, hung or
/// unhappy `mpc` reads as idle and returns immediately: this
/// waits on a holder it can see, and must never become a reason
/// the operator cannot unmount.
fn await_mpd_database_idle_blocking() -> bool {
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(MPD_UPDATE_SETTLE_TIMEOUT_MS);
    loop {
        let out = std::process::Command::new("/usr/bin/mpc")
            .arg("status")
            .output();
        let Ok(out) = out else {
            return true;
        };
        if !out.status.success() {
            return true;
        }
        if !mpd_status_is_updating(&String::from_utf8_lossy(&out.stdout)) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            tracing::info!(
                waited_ms = MPD_UPDATE_SETTLE_TIMEOUT_MS,
                "MPD database update still in flight — unmounting anyway; \
                 an EBUSY from here names mpd as the holder"
            );
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(
            MPD_UPDATE_POLL_INTERVAL_MS,
        ));
    }
}

/// Make MPD let go of everything under this share, then return.
///
/// Both callers wait: Remove, so a playing share can unmount
/// instead of staying mounted after the record is gone, and
/// disconnect, so the umount does not meet a file MPD still has
/// open.
///
/// Three holders, released in the order that makes the next
/// release cheaper:
///   1. `mpc status --format '%file%'` — if the currently
///      playing file is under the prefix, `mpc stop`.
///   2. `mpc playlist -f '%position% %file%'` — delete every
///      queue entry under it, high position to low so the
///      positions do not shift under the enumerate.
///   3. an in-flight database update — waited out, bounded.
///
/// Best-effort throughout: a hung or absent mpc must not block
/// the operator's unmount.
async fn await_mpd_release(mount_root: &std::path::Path) {
    if mount_root.as_os_str().is_empty() {
        return;
    }
    let root = mount_root.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        mpd_stop_and_prune_blocking(&root);
        await_mpd_database_idle_blocking();
    })
    .await;
}

fn mpd_stop_and_prune_blocking(mount_root: &std::path::Path) {
    // What MPD is holding, not what the filesystem calls it.
    // Comparing `%file%` against the absolute mount root never
    // matched, so the stop never fired and the queue was never
    // pruned — the share stayed busy and the umount met EBUSY.
    let Some(root_display) = mpd_relative_mount_prefix(mount_root) else {
        return;
    };
    // Step 1 — stop playback if current URI is under the
    // vanishing prefix. `mpc status --format '%file%'` prints
    // the currently-playing file on its own line when
    // something is loaded; empty when stopped.
    let status = std::process::Command::new("/usr/bin/mpc")
        .arg("--format")
        .arg("%file%")
        .arg("status")
        .output();
    if let Ok(o) = status {
        if o.status.success() {
            let stdout = String::from_utf8_lossy(&o.stdout);
            let current = stdout.lines().next().unwrap_or("").trim();
            if !current.is_empty() && current.starts_with(&root_display) {
                let _ = std::process::Command::new("/usr/bin/mpc")
                    .arg("stop")
                    .output();
                tracing::info!(
                    mount_root = %root_display,
                    current = %current,
                    "mpc stop dispatched — currently-playing file was under vanishing share prefix"
                );
            }
        }
    }

    // Step 2 — enumerate the queue and delete entries under
    // the vanishing prefix. `mpc playlist -f '%position% %file%'`
    // prints `<pos> <file>` one per line.
    let pl = std::process::Command::new("/usr/bin/mpc")
        .arg("-f")
        .arg("%position% %file%")
        .arg("playlist")
        .output();
    let Ok(pl_out) = pl else {
        return;
    };
    if !pl_out.status.success() {
        return;
    }
    let text = String::from_utf8_lossy(&pl_out.stdout);
    // Collect positions (high-to-low) whose file is under the
    // vanishing prefix. High-to-low so a subsequent delete does
    // not shift the positions of yet-to-be-deleted entries.
    let mut positions: Vec<u32> = text
        .lines()
        .filter_map(|line| {
            let (pos_str, file) = line.split_once(' ')?;
            if file.starts_with(&root_display) {
                pos_str.parse::<u32>().ok()
            } else {
                None
            }
        })
        .collect();
    if positions.is_empty() {
        return;
    }
    positions.sort_unstable();
    positions.reverse();
    let deleted = positions.len();
    for pos in &positions {
        let _ = std::process::Command::new("/usr/bin/mpc")
            .arg("del")
            .arg(pos.to_string())
            .output();
    }
    tracing::info!(
        mount_root = %root_display,
        deleted,
        "mpc del pruned queue entries under vanishing share prefix"
    );
}

// ------------------------------ event ring ---------------------------
//
// `network_share_events` subject — one instance per plugin load.
// Publishes a bounded ring of the most recent share-lifecycle
// events (mount / unmount / mount-failed / unmount-failed /
// dialect-probe outcomes) so an operator status pane can show
// "what just happened" without polling the mount-state subject.
//
// Ring capacity matches the widget contract expectation
// (`SHARE_EVENTS_RING_CAPACITY`); older events roll off as new
// events land. The publisher is `Option<...>` so a runtime
// constructed without an event-publisher (unit tests) skips
// publication cleanly.

pub(crate) const SHARE_EVENTS_SUBJECT_TYPE: &str = "network_share_events";
pub(crate) const SHARE_EVENTS_RING_CAPACITY: usize = 32;

/// One entry in the share-events ring. Pub so the `list_events`
/// verb's response type and the subject seed announce speak the
/// same shape end-to-end — a single UI decoder handles both
/// surfaces.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ShareEvent {
    /// Reverse-lookup id of the share the event describes.
    /// Matches [`ShareRecord::share_id`]'s inner string.
    pub share_id: String,
    /// The share's operator-set display name, copied from the
    /// record at the moment the event was written.
    ///
    /// Carried on the event rather than looked up by the
    /// consumer: once the share is removed there is nothing left
    /// to look up, and the line describing its last mount would
    /// otherwise degrade to a bare UUID. The value is whatever
    /// the record held — this never composes or substitutes a
    /// name.
    pub alias: String,
    /// One of `"mounted"`, `"mount_failed"`, `"unmounted"`,
    /// `"unmount_failed"`. Static string so the payload does
    /// not carry a heap allocation for the discriminator.
    pub kind: &'static str,
    /// Failure reason on `mount_failed` / `unmount_failed`
    /// (the classified journal stderr from the mount ladder);
    /// `None` on the success shapes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// CIFS dialect negotiated on a successful mount (e.g.
    /// `"2.0"`, `"3.0"`); `None` on failure shapes and on
    /// non-CIFS success shapes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negotiated_version: Option<String>,
    /// Wall-clock instant the event happened, in milliseconds
    /// since the UNIX epoch (unaffected by monotonic clock
    /// drift — this is a display timestamp, not a duration).
    pub at_ms: u64,
}

impl ShareEvent {
    pub(crate) fn mounted(
        record: &ShareRecord,
        negotiated_version: Option<String>,
        at_ms: u64,
    ) -> Self {
        Self {
            share_id: record.share_id.0.clone(),
            alias: record.alias.clone(),
            kind: "mounted",
            detail: None,
            negotiated_version,
            at_ms,
        }
    }

    pub(crate) fn mount_failed(
        record: &ShareRecord,
        detail: String,
        at_ms: u64,
    ) -> Self {
        Self {
            share_id: record.share_id.0.clone(),
            alias: record.alias.clone(),
            kind: "mount_failed",
            detail: Some(detail),
            negotiated_version: None,
            at_ms,
        }
    }

    pub(crate) fn unmounted(record: &ShareRecord, at_ms: u64) -> Self {
        Self {
            share_id: record.share_id.0.clone(),
            alias: record.alias.clone(),
            kind: "unmounted",
            detail: None,
            negotiated_version: None,
            at_ms,
        }
    }

    pub(crate) fn unmount_failed(
        record: &ShareRecord,
        detail: String,
        at_ms: u64,
    ) -> Self {
        Self {
            share_id: record.share_id.0.clone(),
            alias: record.alias.clone(),
            kind: "unmount_failed",
            detail: Some(detail),
            negotiated_version: None,
            at_ms,
        }
    }
}

/// Snapshot envelope published as the `network_share_events`
/// subject state AND returned by the `network.share.list_events`
/// read verb. Latest N events in insertion order (oldest
/// first). Pub so the read verb's [`ListEventsResponse`] and
/// the subject seed announce speak the same shape end-to-end;
/// a single UI decoder handles both surfaces.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ShareEventsEnvelope {
    /// Last N lifecycle events in insertion order (oldest
    /// first). Empty at boot until the first mount / unmount
    /// attempt completes; bounded by `SHARE_EVENTS_RING_CAPACITY`
    /// so a long-lived runtime does not grow the payload
    /// without bound.
    pub events: Vec<ShareEvent>,
    /// Wall-clock instant the snapshot was taken (independent
    /// of the newest event's `at_ms` — this timestamp reflects
    /// when the read verb / subject announce ran, useful for
    /// clock-drift diagnostics against consumer displays).
    pub last_update_at: std::time::SystemTime,
}

/// Wall-clock in milliseconds since UNIX epoch. Used as the
/// runtime's default `now_fn` when the caller has not injected
/// one via the builder.
fn default_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Builder for [`NetworkSharesRuntime`] with pluggable
/// executor / credential fetcher / mount program / timeout /
/// clock. Every method returns `Self` so calls chain.
pub struct NetworkSharesRuntimeBuilder {
    state: NetworkSharesState,
    path: PathBuf,
    executor: Option<Arc<dyn MountExecutor>>,
    credentials: Option<Arc<dyn CredentialFetcher>>,
    credential_store: Option<Arc<dyn CredentialStore>>,
    mount_program: Option<String>,
    mount_wrapper_args: Option<Vec<String>>,
    umount_program: Option<String>,
    umount_wrapper_args: Option<Vec<String>>,
    mount_timeout_ms: Option<u64>,
    avahi_browse_program: Option<String>,
    avahi_browse_timeout_ms: Option<u64>,
    smbclient_program: Option<String>,
    smbclient_timeout_ms: Option<u64>,
    showmount_program: Option<String>,
    now_fn: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    // Same shape as the runtime struct's `mount_point_check`
    // field: `Arc<dyn Fn(&Path) -> bool + Send + Sync>`. The
    // `Option<...>` wrapper crosses clippy's type_complexity
    // score threshold here (adding `Option` adds enough to
    // trip the check even though the same inner type is used
    // uncomplained-of elsewhere in the file). Keeping the
    // shape consistent with the runtime struct beats
    // factoring a one-off type alias.
    #[allow(clippy::type_complexity)]
    mount_point_check: Option<Arc<dyn Fn(&Path) -> bool + Send + Sync>>,
    // Same shape as the runtime struct's `holder_probe`.
    holder_probe: Option<HolderProbe>,
    // Same shape as the runtime struct's `host_reachable`.
    host_reachable: Option<HostReachableProbe>,
    l3_gate: Option<L3Gate>,
    l3_wait_ms: Option<u64>,
}

impl NetworkSharesRuntimeBuilder {
    /// Install a custom [`MountExecutor`] (typically a mock in
    /// tests or a sudo-wrapping variant in vendor distributions).
    pub fn with_executor(mut self, executor: Arc<dyn MountExecutor>) -> Self {
        self.executor = Some(executor);
        self
    }

    /// Install a custom [`CredentialFetcher`] (typically the
    /// framework's `crate::credentials::CredentialVault`
    /// bridged through a small adapter).
    pub fn with_credentials(
        mut self,
        credentials: Arc<dyn CredentialFetcher>,
    ) -> Self {
        self.credentials = Some(credentials);
        self
    }

    /// Install a read-write [`CredentialStore`]. The production
    /// path passes [`FileCredentialStore`] wrapping the plugin's
    /// `credentials_dir`; test fixtures pass a mock. When both
    /// `with_credentials` and `with_credential_store` are called,
    /// the store also supplies the fetcher (the store's own
    /// `fetch_password` is used).
    pub fn with_credential_store(
        mut self,
        store: Arc<dyn CredentialStore>,
    ) -> Self {
        self.credential_store = Some(store);
        self
    }

    /// Override the mount program. Defaults to `/bin/mount`;
    /// vendor distributions wanting `sudo -n /bin/mount` set
    /// `program = "sudo"` and prefix `-n /bin/mount` in the
    /// args by wrapping the [`MountExecutor`] instead of
    /// setting this — sudo has different argv shape.
    pub fn with_mount_program(mut self, program: String) -> Self {
        self.mount_program = Some(program);
        self
    }

    /// Override the umount program. Defaults to `/bin/umount`.
    /// Same wrapping notes as [`Self::with_mount_program`] for
    /// sudo scenarios.
    pub fn with_umount_program(mut self, program: String) -> Self {
        self.umount_program = Some(program);
        self
    }

    /// Override the `avahi-browse` program path (default
    /// `/usr/bin/avahi-browse`).
    pub fn with_avahi_browse_program(mut self, program: String) -> Self {
        self.avahi_browse_program = Some(program);
        self
    }

    /// Override the `avahi-browse` timeout in milliseconds
    /// (default [`DEFAULT_AVAHI_BROWSE_TIMEOUT_MS`]).
    pub fn with_avahi_browse_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.avahi_browse_timeout_ms = Some(timeout_ms);
        self
    }

    /// Override the `smbclient` program path (default
    /// `/usr/bin/smbclient`).
    pub fn with_smbclient_program(mut self, program: String) -> Self {
        self.smbclient_program = Some(program);
        self
    }

    /// Override the `showmount` program path (default
    /// `/usr/sbin/showmount`).
    pub fn with_showmount_program(mut self, program: String) -> Self {
        self.showmount_program = Some(program);
        self
    }

    /// Override the per-host `smbclient` timeout in milliseconds
    /// (default [`DEFAULT_SMBCLIENT_TIMEOUT_MS`]).
    pub fn with_smbclient_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.smbclient_timeout_ms = Some(timeout_ms);
        self
    }

    /// Override the per-attempt subprocess timeout in
    /// milliseconds. Default is [`DEFAULT_MOUNT_TIMEOUT_MS`].
    pub fn with_mount_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.mount_timeout_ms = Some(timeout_ms);
        self
    }

    /// Override the clock (test path).
    pub fn with_now_fn(
        mut self,
        now_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        self.now_fn = Some(now_fn);
        self
    }

    /// Inject the host-reachability probe. Production installs
    /// [`default_host_reachable`] at plugin load; tests use this
    /// to hold a NAS down without opening a socket.
    pub fn with_host_reachable(mut self, probe: HostReachableProbe) -> Self {
        self.host_reachable = Some(probe);
        self
    }

    /// Override the mount-point probe (test path). Production
    /// defaults to [`is_path_mounted`]. Tests that exercise the
    /// already-mounted adopt path inject a closure returning
    /// true for the fixture mount root.
    pub fn with_mount_point_check(
        mut self,
        check: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    ) -> Self {
        self.mount_point_check = Some(check);
        self
    }

    /// Override the holder probe consulted when an unmount is
    /// refused (test path). Production shells out to `fuser`.
    /// Tests inject a fixture so the refusal path can be proven
    /// without a busy mount.
    pub fn with_holder_probe(mut self, probe: HolderProbe) -> Self {
        self.holder_probe = Some(probe);
        self
    }

    /// Install the L3 gate boot-mount waits on. Without one,
    /// boot-mount proceeds immediately.
    pub fn with_l3_gate(mut self, gate: L3Gate) -> Self {
        self.l3_gate = Some(gate);
        self
    }

    /// Override how long boot-mount waits for L3.
    pub fn with_l3_wait_ms(mut self, ms: u64) -> Self {
        self.l3_wait_ms = Some(ms);
        self
    }

    /// Wrap mount + umount with `sudo -n` so the plugin can
    /// invoke the mount helper as root even when running under a
    /// non-root service identity. Sets `mount_program = "sudo"`
    /// with wrapper args `["-n", "/bin/mount"]` (and the umount
    /// equivalents). Requires a distribution-provided sudoers
    /// drop-in permitting the exact commands; the reference
    /// distribution ships one at
    /// `dist/sudoers.d/evo-network-shares.in`.
    ///
    /// Callers pass `true` when the plugin's service identity is
    /// non-root, `false` when the identity is root. Production
    /// wiring picks up the effective UID at load time.
    ///
    /// Both variants invoke `systemd-mount --collect` /
    /// `systemd-umount` so the mount lands in the host mount
    /// namespace, visible to every sibling systemd unit (mpd,
    /// artwork, metadata). See NETWORK-SOURCES-DESIGN.md §5.6.1
    /// for the namespace rationale.
    pub fn with_sudo_wrapping(mut self, sudo: bool) -> Self {
        if sudo {
            self.mount_program = Some("sudo".to_string());
            self.mount_wrapper_args = Some(vec![
                "-n".to_string(),
                "/usr/bin/systemd-mount".to_string(),
            ]);
            self.umount_program = Some("sudo".to_string());
            self.umount_wrapper_args = Some(vec![
                "-n".to_string(),
                "/usr/bin/systemd-umount".to_string(),
            ]);
        } else {
            self.mount_program = Some("/usr/bin/systemd-mount".to_string());
            self.mount_wrapper_args = Some(Vec::new());
            self.umount_program = Some("/usr/bin/systemd-umount".to_string());
            self.umount_wrapper_args = Some(Vec::new());
        }
        self
    }

    /// Finalise into a runtime.
    pub fn build(self) -> NetworkSharesRuntime {
        let now_fn: Arc<dyn Fn() -> u64 + Send + Sync> =
            self.now_fn.unwrap_or_else(|| Arc::new(default_now_ms));
        let share_states = seed_share_states(&self.state, now_fn());
        NetworkSharesRuntime {
            inner: Arc::new(Mutex::new(NetworkSharesInner {
                state: self.state,
                path: self.path,
            })),
            // No probe installed means "assume reachable", which is
            // the behaviour a runtime built without one has always
            // had. Production installs `default_host_reachable`
            // explicitly at plugin load, the same way the L3 gate is
            // installed; a unit suite that never asks for one never
            // opens a socket.
            host_reachable: self
                .host_reachable
                .unwrap_or_else(|| Arc::new(|_: &str, _: u16| true)),
            executor: self
                .executor
                .unwrap_or_else(|| Arc::new(SubprocessMountExecutor)),
            credentials: self.credentials.unwrap_or_else(|| {
                // When only a credential_store was supplied,
                // route reads through the store — it implements
                // CredentialFetcher too (via the supertrait bound).
                // Wrapped in CredentialStoreAsFetcher because a bare
                // `as Arc<dyn CredentialFetcher>` needs trait
                // upcasting, unstable before Rust 1.86.
                self.credential_store
                    .as_ref()
                    .map(|s| {
                        Arc::new(CredentialStoreAsFetcher(Arc::clone(s)))
                            as Arc<dyn CredentialFetcher>
                    })
                    .unwrap_or_else(|| Arc::new(NoCredentialFetcher))
            }),
            credential_store: self.credential_store,
            mount_program: self
                .mount_program
                .unwrap_or_else(|| "/bin/mount".to_string()),
            mount_wrapper_args: self.mount_wrapper_args.unwrap_or_default(),
            umount_program: self
                .umount_program
                .unwrap_or_else(|| "/bin/umount".to_string()),
            umount_wrapper_args: self.umount_wrapper_args.unwrap_or_default(),
            mount_timeout_ms: self
                .mount_timeout_ms
                .unwrap_or(DEFAULT_MOUNT_TIMEOUT_MS),
            avahi_browse_program: self
                .avahi_browse_program
                .unwrap_or_else(|| "/usr/bin/avahi-browse".to_string()),
            avahi_browse_timeout_ms: self
                .avahi_browse_timeout_ms
                .unwrap_or(DEFAULT_AVAHI_BROWSE_TIMEOUT_MS),
            smbclient_program: self
                .smbclient_program
                .unwrap_or_else(|| "/usr/bin/smbclient".to_string()),
            showmount_program: self
                .showmount_program
                .unwrap_or_else(|| "/usr/sbin/showmount".to_string()),
            smbclient_timeout_ms: self
                .smbclient_timeout_ms
                .unwrap_or(DEFAULT_SMBCLIENT_TIMEOUT_MS),
            discovered: Arc::new(Mutex::new(Vec::new())),
            share_states: Arc::new(Mutex::new(share_states)),
            publisher: StdMutex::new(None),
            now_fn,
            // Production default = host-table probe (lib.rs uses
            // builder()). Under `cfg(test)` default to never-
            // mounted so the crate's unit suite stays hermetic on
            // machines with a live NAS mount; adopt-path tests
            // inject `with_mount_point_check` explicitly.
            mount_point_check: self.mount_point_check.unwrap_or_else(|| {
                #[cfg(test)]
                {
                    Arc::new(|_: &Path| false)
                }
                #[cfg(not(test))]
                {
                    Arc::new(|p: &Path| is_path_mounted(p))
                }
            }),
            // Production default = `fuser`; tests may inject a
            // fixture. No cfg(test) split: the default forks
            // nothing until an unmount is actually refused, and
            // a unit suite that never refuses never calls it.
            holder_probe: self
                .holder_probe
                .unwrap_or_else(|| Arc::new(fuser_holders_blocking)),
            l3_gate: self.l3_gate,
            l3_wait_ms: self.l3_wait_ms.unwrap_or(DEFAULT_L3_WAIT_MS),
            boot_sweep_done: std::sync::atomic::AtomicBool::new(false),
            share_events_ring: Arc::new(StdMutex::new(
                std::collections::VecDeque::with_capacity(
                    SHARE_EVENTS_RING_CAPACITY,
                ),
            )),
        }
    }
}

/// Seed the per-share state map with an `Unmounted` entry per
/// configured record. Called on runtime construction so
/// [`NetworkSharesRuntime::attach_subject_publisher`] can announce
/// a subject for every persisted share without racing an initial
/// mount.
fn seed_share_states(
    state: &NetworkSharesState,
    now_ms: u64,
) -> HashMap<ShareId, ShareStateEntry> {
    state
        .shares
        .iter()
        .map(|r| {
            (
                r.share_id.clone(),
                ShareStateEntry {
                    alias: r.alias.clone(),
                    state: MountState::Unmounted,
                    reason: None,
                    failure_class: None,
                    negotiated_vers: None,
                    // Boot seed, not a gesture: a restart must
                    // not inherit a forced detach.
                    operator_detached: false,
                    last_transition_at_ms: now_ms,
                },
            )
        })
        .collect()
}

#[async_trait]
impl NetworkSharesHandle for NetworkSharesRuntime {
    async fn list_configured(
        &self,
    ) -> Result<Vec<ShareRecord>, SharesStateError> {
        let g = self.inner.lock().await;
        Ok(g.state.shares.clone())
    }

    async fn get_share(
        &self,
        share_id: &ShareId,
    ) -> Result<Option<ShareRecord>, SharesStateError> {
        let g = self.inner.lock().await;
        Ok(g.state.find(share_id).cloned())
    }

    async fn add_share(
        &self,
        record: ShareRecord,
    ) -> Result<ShareId, SharesStateError> {
        // Refuse before the record reaches the store: a share
        // that cannot be named, or that names no target, is not
        // created.
        refuse_blank_alias(&record.alias)?;
        refuse_blank_field(&record.host, SharesStateError::BlankHost)?;
        refuse_blank_field(&record.path, SharesStateError::BlankPath)?;
        let id = record.share_id.clone();
        let record_clone = record.clone();
        let configured_envelope = {
            let mut g = self.inner.lock().await;
            g.state.insert(record)?;
            g.state.save(&g.path)?;
            ConfiguredSharesEnvelope {
                shares: g.state.shares.clone(),
                last_update_at: SystemTime::now(),
            }
        };
        self.seed_share_state_entry(&record_clone).await;
        self.schedule_republish_configured(configured_envelope);
        Ok(id)
    }

    async fn edit_share(
        &self,
        share_id: &ShareId,
        edits: ShareEdits,
    ) -> Result<bool, SharesStateError> {
        // Refuse before the lock is taken, so a blank rename or
        // retarget never reaches the record or the state file.
        // A field the edit omits is still a no-op on it.
        if let Some(alias) = edits.alias.as_deref() {
            refuse_blank_alias(alias)?;
        }
        if let Some(host) = edits.host.as_deref() {
            refuse_blank_field(host, SharesStateError::BlankHost)?;
        }
        if let Some(path) = edits.path.as_deref() {
            refuse_blank_field(path, SharesStateError::BlankPath)?;
        }
        let (changed, material, alias, mount_root, configured_envelope) = {
            let mut g = self.inner.lock().await;
            let record = g.state.find_mut(share_id).ok_or_else(|| {
                SharesStateError::ShareNotFound {
                    id: share_id.clone(),
                }
            })?;
            // Snapshot material intent BEFORE the mutation so the
            // caller can decide whether to cycle the mount. Cosmetic
            // edits (alias only) do not need a remount; material
            // edits (host / path / fstype / creds / options) do.
            let material = edits.is_material_against(record);
            // The mount point is not editable, so this is the
            // same path before and after the mutation.
            let mount_root = record.mount_root.clone();
            let changed = edits.apply_to(record);
            let alias = record.alias.clone();
            if changed {
                g.state.save(&g.path)?;
            }
            let envelope = ConfiguredSharesEnvelope {
                shares: g.state.shares.clone(),
                last_update_at: SystemTime::now(),
            };
            (changed, material, alias, mount_root, envelope)
        };
        if changed {
            self.update_share_state_alias(share_id, &alias).await;
            self.schedule_republish_configured(configured_envelope);
        }
        // Material change on a share the OS still has mounted:
        // unmount + remount so the OS-side mount reflects the
        // edited record.
        //
        // Keyed on the host mount table, not on what the subject
        // says. A share can be recorded Failed while its mount is
        // still up — a probe that failed after the mount landed,
        // or a state that has not reconciled yet — and editing
        // the credentials of a share in that condition has to
        // cycle the real mount, or the operator changes a
        // password and the old mount keeps serving. The converse
        // matters too: a subject still claiming Mounted over a
        // path the OS no longer has must not fire a cycle against
        // nothing.
        //
        // Silent no-op when the path is not mounted; the next
        // mount attempt naturally picks up the new record. Errors
        // from the cycle are logged but do NOT fail the edit —
        // the persisted state is authoritative and the operator
        // can retry mount from the UI. Fire the cycle via
        // `mount_share` / `unmount_share` so the F1.1 / F1.2
        // hooks (MPD library update + queue safety + event ring)
        // apply uniformly.
        if changed && material {
            let os_has_mount = (self.mount_point_check)(&mount_root);
            if os_has_mount {
                if let Err(e) = self.unmount_share(share_id).await {
                    tracing::warn!(
                        share_id = %share_id,
                        error = %e,
                        "edit_share: pre-remount unmount failed; leaving \
                         share in prior mount state"
                    );
                } else if let Err(e) = self.mount_share(share_id).await {
                    tracing::warn!(
                        share_id = %share_id,
                        error = %e,
                        "edit_share: post-edit remount failed; share is \
                         now in Failed state per set_share_state"
                    );
                }
            }
        }
        Ok(changed)
    }

    async fn remove_share(
        &self,
        share_id: &ShareId,
    ) -> Result<ShareRecord, SharesStateError> {
        let (removed, configured_envelope) = {
            let mut g = self.inner.lock().await;
            let removed = g.state.remove(share_id)?;
            g.state.save(&g.path)?;
            let envelope = ConfiguredSharesEnvelope {
                shares: g.state.shares.clone(),
                last_update_at: SystemTime::now(),
            };
            (removed, envelope)
        };
        self.drop_share_state_entry(share_id).await;

        // Delete the mount-root directory if it is empty. The
        // wire caller (network.share.remove handler) performs a
        // best-effort unmount before calling us, so a clean
        // remove should find the mount-root vacated. The empty-
        // only guard means we never destroy operator files that
        // happen to sit under the mount-root because unmount
        // failed or the directory was populated outside the
        // framework's flow — the operator sees a leftover
        // directory in that case, distinct from silent data
        // loss.
        //
        // Skipped when the mount-root path is empty (legacy
        // records) or does not exist (already removed).
        let mount_root = &removed.mount_root;
        if !mount_root.as_os_str().is_empty() && mount_root.exists() {
            match std::fs::remove_dir(mount_root) {
                Ok(()) => {
                    tracing::info!(
                        share_id = %share_id,
                        mount_root = %mount_root.display(),
                        "removed empty mount-root directory after \
                         share removal"
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Race with something else deleting it; nothing
                    // to do.
                }
                Err(e) => {
                    tracing::warn!(
                        share_id = %share_id,
                        mount_root = %mount_root.display(),
                        error = %e,
                        "mount-root not removed (likely not empty — \
                         operator data present or unmount did not \
                         drain); leaving directory in place"
                    );
                }
            }
        }

        // Trigger an MPD library update for the removed path.
        // Without this, dead share entries linger in MPD's
        // database until something else (a mount / restart /
        // manual mpc update) forces a rescan — the operator
        // then sees the removed share still surfacing in the
        // library view. Best-effort: failure here does not fail
        // the remove call.
        trigger_mpd_update_best_effort(mount_root);

        self.schedule_republish_configured(configured_envelope);
        Ok(removed)
    }

    async fn mount_share(
        &self,
        share_id: &ShareId,
    ) -> Result<MountReport, MountError> {
        // Clone the record out of the mutex so mount attempts
        // (which may take many seconds under the probe ladder)
        // don't hold the write lock and block concurrent CRUD.
        let record = {
            let g = self.inner.lock().await;
            g.state.find(share_id).cloned().ok_or_else(|| {
                MountError::ShareNotFound {
                    id: share_id.clone(),
                }
            })?
        };

        // OS-truth short-circuit. `systemd-mount` lands shares in
        // the host namespace; those mounts survive steward /
        // plugin restart. Re-probing an already-active mount
        // walks the dialect ladder, clears persisted_vers, and
        // publishes Failed while the mount is healthy — the
        // exact "Audio" tile bug. Adopt before the credential
        // check or mkdir so a live mount is never refused for a
        // missing password or put through a destructive remount.
        if (self.mount_point_check)(&record.mount_root) {
            let start_ms = (self.now_fn)();
            let was_mounted = {
                let g = self.share_states.lock().await;
                matches!(
                    g.get(share_id).map(|e| &e.state),
                    Some(MountState::Mounted)
                )
            };
            let report =
                self.adopt_existing_os_mount(&record, start_ms).await?;
            self.set_share_state(
                share_id,
                MountState::Mounted,
                None,
                report.negotiated_version.clone(),
            )
            .await;
            if !was_mounted {
                trigger_mpd_update_best_effort(&record.mount_root);
                self.publish_share_event(ShareEvent::mounted(
                    &record,
                    report.negotiated_version.clone(),
                    (self.now_fn)(),
                ))
                .await;
            }
            return Ok(report);
        }

        // Reachability before effort. The boot gate asks whether
        // this device has a network; it cannot ask whether the
        // server is there, and carrier has never implied that. A
        // NAS that is off, still booting, or on an unroutable
        // subnet answers nothing, and every mount attempt against
        // it walks the whole dialect ladder and its timeouts
        // before failing — minutes of silence, then a verdict
        // about SMB dialects that the server never participated
        // in.
        //
        // One refused connection replaces that. It also makes the
        // retry cadence honest: a share waiting on an absent host
        // now costs a poll per tick instead of a ladder burn, so
        // the pass returns in time to notice the moment the NAS
        // comes back.
        //
        // Placed after the OS-truth adopt so a live mount is never
        // second-guessed by a probe, and before credential work so
        // an absent server is reported as absent rather than as a
        // missing password.
        {
            let host = record.host.trim().to_string();
            if !host.is_empty() {
                let port = probe_port_for_fstype(record.fstype);
                if !self.host_answers(&host, port).await {
                    let err = MountError::HostUnreachable { host, port };
                    // Classified, not bare: the short poll selects
                    // on this class, so a state written without it
                    // would leave the share on the remount cadence
                    // — the very wait this cut removes.
                    let class = err.failure_class();
                    self.set_share_state_classified(
                        share_id,
                        MountState::Failed,
                        Some(err.to_string()),
                        Some(class),
                        None,
                    )
                    .await;
                    return Err(err);
                }
            }
        }

        // Mounting spends what the vault already holds. A
        // UserPassword share whose credential_key is absent is
        // refused here and nothing is asked for: the secret is
        // typed on the Add / Edit dialog, which is the only
        // surface that stocks it. Guest / KeyFile records
        // short-circuit to Ok(()).
        //
        // Publish the outcome the same way a helper failure
        // does, so a prior HostUnreachable reason ("did not
        // answer") does not stay painted over a share that is
        // simply missing its password. Permanent either way, so
        // neither the remount cadence nor the unreachable poll
        // storms.
        if let Err(e) = self.ensure_credential_stocked(&record).await {
            if matches!(e, MountError::CredentialMissing { .. }) {
                // Not a failure of the share — nothing about it
                // is broken and nothing was attempted. It simply
                // has no secret yet, so it stays down and says
                // which key is missing. Failed would paint a
                // fault the operator cannot act on and would put
                // the tile in the retry set; Permanent keeps the
                // cadence off it until Edit stocks the vault.
                self.set_share_state_classified(
                    share_id,
                    MountState::Unmounted,
                    Some(format!("{e}")),
                    Some(e.failure_class()),
                    None,
                )
                .await;
            } else {
                self.set_share_failed(share_id, &e).await;
            }
            return Err(e);
        }

        // Ensure the per-share mount directory exists. The
        // distribution installer provisions the NAS root
        // (`/var/lib/evo/music/NAS`) at first-boot per the
        // four-primitive install/reset contract; it cannot know
        // future operator-chosen aliases, so the per-share
        // subdirectory is the plugin's responsibility. The
        // service user owns the NAS root, so `create_dir_all`
        // does not need elevation. Without this step, mount.cifs
        // fails ENOENT at every dialect before touching the
        // network — the operator sees "dialect probe exhausted"
        // when the real cause is a missing folder.
        self.ensure_mount_directory(share_id, &record.mount_root);

        let start_ms = (self.now_fn)();

        self.set_share_state(share_id, MountState::Mounting, None, None)
            .await;

        let result = match record.fstype {
            FsType::Cifs => self.mount_cifs(&record, start_ms).await,
            FsType::Nfs => self.mount_nfs(&record, start_ms).await,
        };

        match &result {
            Ok(report) => {
                self.set_share_state(
                    share_id,
                    MountState::Mounted,
                    None,
                    report.negotiated_version.clone(),
                )
                .await;
                // Kick MPD to walk the freshly-mounted tree so the
                // Library projection shows the NAS content without
                // an operator "rescan" ritual. Fire-and-forget: a
                // hung `mpc update` never blocks the mount response;
                // failure logs at debug. Same helper the remove path
                // uses so the plugin has one MPD-side coupling point.
                trigger_mpd_update_best_effort(&record.mount_root);
                self.publish_share_event(ShareEvent::mounted(
                    &record,
                    report.negotiated_version.clone(),
                    (self.now_fn)(),
                ))
                .await;
            }
            Err(e) => {
                self.publish_share_event(ShareEvent::mount_failed(
                    &record,
                    format!("{e}"),
                    (self.now_fn)(),
                ))
                .await;
                // Password refresh on auth-refusal (NETWORK-
                // SOURCES-DESIGN.md §5.6.5): delete the vault
                // entry rather than re-offer a secret the
                // server has already rejected. The next mount
                // refuses for a missing credential until the
                // operator stocks the new one on Edit. Honest
                // response to NAS-side password rotation.
                if let MountError::AuthenticationRefused { .. } = e {
                    if let Credentials::UserPassword {
                        credential_key, ..
                    } = &record.credentials
                    {
                        if let Some(store) = self.credential_store.as_ref() {
                            if let Err(delete_err) =
                                store.delete_password(credential_key).await
                            {
                                tracing::warn!(
                                    plugin = crate::PLUGIN_NAME,
                                    key = credential_key,
                                    error = %delete_err,
                                    "auth-refused vault delete failed; \
                                     next mount attempt will re-fetch the \
                                     old (rejected) password"
                                );
                            } else {
                                tracing::info!(
                                    plugin = crate::PLUGIN_NAME,
                                    key = credential_key,
                                    "auth-refused; vault entry cleared so \
                                     next mount re-prompts the operator"
                                );
                            }
                        }
                    }
                }
                self.set_share_failed(share_id, e).await;
            }
        }

        result
    }

    async fn unmount_share(
        &self,
        share_id: &ShareId,
    ) -> Result<(), MountError> {
        self.unmount_share_ex(share_id, false).await
    }

    async fn list_discovered(&self) -> Vec<DiscoveredNas> {
        let g = self.discovered.lock().await;
        g.clone()
    }

    async fn refresh_discovery(
        &self,
    ) -> Result<Vec<DiscoveredNas>, MountError> {
        // SMB browse failure is fatal: the prior cache stays.
        // An NFS browse failure does not wipe the SMB list.
        let smb = self.browse_service("_smb._tcp").await?;

        // A browser cut off at its deadline before it resolved
        // any record has told us nothing about the LAN, so a
        // discovered list that already exists stays as it is. A
        // browser that finished and found nothing is an empty LAN
        // and clears it. With no list yet there is nothing to
        // keep and the empty result is the answer.
        if smb.deadline_hit && !smb.resolved_any {
            let cache = self.discovered.lock().await;
            if !cache.is_empty() {
                return Ok(cache.clone());
            }
        }
        let hosts = smb.hosts;

        // Per host, enumerate shares via smbclient. A per-host
        // failure is NOT fatal — the NAS is still recorded with
        // empty shares so the operator can add it manually.
        let mut result = Vec::with_capacity(hosts.len());
        for (name, ip) in hosts {
            let list_args = build_smbclient_list_args(&ip);
            let list_out = self
                .executor
                .run(
                    &self.smbclient_program,
                    &list_args,
                    self.smbclient_timeout_ms,
                )
                .await;
            match list_out {
                Ok(out) if out.exit_code == Some(0) => {
                    let stdout_s = String::from_utf8_lossy(&out.stdout);
                    let stderr_s = String::from_utf8_lossy(&out.stderr);
                    let shares = parse_smbclient_disk_lines(&stdout_s);
                    let advertised_dialect = parse_smbclient_dialect(&stderr_s);
                    result.push(DiscoveredNas {
                        name,
                        ip,
                        advertised_dialect,
                        shares,
                        fstype: default_discovered_fstype(),
                    });
                }
                Ok(_) | Err(_) => {
                    result.push(DiscoveredNas {
                        name,
                        ip,
                        advertised_dialect: None,
                        shares: Vec::new(),
                        fstype: default_discovered_fstype(),
                    });
                }
            }
        }

        if let Ok(nfs) = self.browse_service("_nfs._tcp").await {
            for (name, ip) in nfs.hosts {
                if result.iter().any(|n| n.ip == ip) {
                    continue;
                }
                let exports = match self
                    .executor
                    .run(
                        &self.showmount_program,
                        &build_showmount_args(&ip),
                        self.smbclient_timeout_ms,
                    )
                    .await
                {
                    Ok(out) if out.exit_code == Some(0) => {
                        parse_showmount_exports(&String::from_utf8_lossy(
                            &out.stdout,
                        ))
                    }
                    _ => Vec::new(),
                };
                result.push(DiscoveredNas {
                    name,
                    ip,
                    advertised_dialect: None,
                    shares: exports,
                    fstype: "nfs".to_string(),
                });
            }
        }

        let envelope = {
            let mut cache = self.discovered.lock().await;
            *cache = result.clone();
            DiscoveredNasEnvelope {
                nas: cache.clone(),
                last_refresh_at: SystemTime::now(),
            }
        };
        self.schedule_republish_discovered(envelope);
        Ok(result)
    }
}

impl NetworkSharesRuntime {
    /// One `avahi-browse -trkp <service>` sweep.
    ///
    /// The browse deadline ends the browse: the entries the
    /// browser had printed by then are the result, and none at
    /// all is an empty result, not a failure. A non-zero exit
    /// before the deadline, or a browser that cannot be spawned,
    /// is an error; the caller decides whether that wipes the
    /// refresh.
    ///
    /// The outcome also says whether the deadline ended the
    /// browse and whether the browser resolved any record, so the
    /// caller can tell an empty LAN (the browser finished and
    /// found nothing) from a browser that was cut off before it
    /// had said anything.
    async fn browse_service(
        &self,
        service: &str,
    ) -> Result<BrowseOutcome, MountError> {
        let args = build_avahi_browse_args_for(service);
        let bounded = self
            .executor
            .run_until_deadline(
                &self.avahi_browse_program,
                &args,
                self.avahi_browse_timeout_ms,
            )
            .await?;
        let browse_out = bounded.output;
        // A browser cut off at its deadline has no exit status of
        // its own; what it wrote is the answer.
        if !bounded.deadline_hit && browse_out.exit_code != Some(0) {
            return Err(MountError::MountFailed {
                id: ShareId(String::new()),
                exit_code: browse_out.exit_code,
                stderr: String::from_utf8_lossy(&browse_out.stderr)
                    .into_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&browse_out.stdout).into_owned();
        let resolved = parse_avahi_browse_output(&stdout);
        Ok(BrowseOutcome {
            resolved_any: !resolved.is_empty(),
            hosts: filter_self_out(resolved),
            deadline_hit: bounded.deadline_hit,
        })
    }

    /// CIFS mount execution: fast-path with persisted dialect
    /// first, then full probe ladder on failure or if no
    /// dialect has been persisted yet. Successful dialect is
    /// written back to [`ShareRecord::persisted_vers`] and
    /// [`ShareRecord::last_mounted_at_ms`] is updated before
    /// this method returns Ok.
    async fn mount_cifs(
        &self,
        record: &ShareRecord,
        start_ms: u64,
    ) -> Result<MountReport, MountError> {
        // Stage a credentials file for UserPassword records. The
        // path is returned so build_cifs_mount_args can reference
        // it via `credentials=<path>`; the file body carries
        // username / password / domain — the password never
        // touches argv. The file is deleted at the end of this
        // function regardless of success / failure.
        let creds_file = self.stage_mount_credentials_file(record).await?;
        let creds_path: Option<PathBuf> =
            creds_file.as_ref().map(|g| g.0.clone());

        let result = self
            .mount_cifs_with_creds_file(record, start_ms, creds_path.as_deref())
            .await;

        drop(creds_file);
        result
    }

    async fn mount_cifs_with_creds_file(
        &self,
        record: &ShareRecord,
        start_ms: u64,
        creds_path: Option<&Path>,
    ) -> Result<MountReport, MountError> {
        // Credentials invariant: UserPassword mounts MUST carry a
        // staged credentials file. Falling through without one
        // makes mount.cifs attempt anonymous/guest auth and
        // mislabels the resulting ACCESS_DENIED as dialect
        // exhaustion. Fail closed before any helper invocation.
        if let Credentials::UserPassword { credential_key, .. } =
            &record.credentials
        {
            if creds_path.is_none() {
                return Err(MountError::CredentialMissing {
                    key: credential_key.clone(),
                });
            }
        }

        // Determine which dialect(s) to try.
        let ladder: Vec<&str> =
            if let Some(persisted) = record.persisted_vers.as_deref() {
                // Fast-path: try the persisted dialect first. If it
                // fails we fall through to the full ladder with the
                // persisted dialect elided (we already tried it).
                vec![persisted]
            } else {
                CIFS_VERS_PROBE_LADDER.to_vec()
            };

        let mut attempted: Vec<String> = Vec::new();
        // Operator-facing last error must be the classified
        // (journal) stderr when available — not systemd-mount's
        // opaque "Job failed" text.
        let mut last_error = String::new();
        for dialect in &ladder {
            if let Some(report) = self
                .attempt_cifs_dialect_tracked(
                    record,
                    dialect,
                    creds_path,
                    start_ms,
                    &mut attempted,
                    &mut last_error,
                )
                .await?
            {
                return Ok(report);
            }
        }

        // Fast-path exhausted with a persisted dialect that no
        // longer works — clear it and rerun the full ladder.
        // Do NOT clear persisted_vers when the OS mount is still
        // active (adopt path returns above before we get here).
        if record.persisted_vers.is_some() {
            self.clear_persisted_vers(&record.share_id).await?;
            for dialect in CIFS_VERS_PROBE_LADDER {
                // Skip the dialect we just tried on the fast-path.
                if Some(*dialect) == record.persisted_vers.as_deref() {
                    continue;
                }
                if let Some(report) = self
                    .attempt_cifs_dialect_tracked(
                        record,
                        dialect,
                        creds_path,
                        start_ms,
                        &mut attempted,
                        &mut last_error,
                    )
                    .await?
                {
                    return Ok(report);
                }
            }
        }

        Err(MountError::DialectProbeExhausted {
            attempted,
            last_error,
        })
    }

    /// One CIFS dialect attempt. Returns `Ok(Some(report))` on
    /// success or OS-mount adopt, `Ok(None)` when the attempt
    /// failed with a non-short-circuit reason (caller continues
    /// the ladder), or `Err` for short-circuit failures
    /// (auth-refusal / directory-missing).
    async fn attempt_cifs_dialect_tracked(
        &self,
        record: &ShareRecord,
        dialect: &str,
        creds_path: Option<&Path>,
        start_ms: u64,
        attempted: &mut Vec<String>,
        last_error: &mut String,
    ) -> Result<Option<MountReport>, MountError> {
        attempted.push(dialect.to_string());
        let args = self.wrap_mount_args(build_cifs_mount_args(
            record, dialect, creds_path,
        ));
        let output = match self
            .executor
            .run(&self.mount_program, &args, self.mount_timeout_ms)
            .await
        {
            Ok(output) => output,
            // A timed-out or unspawnable attempt says nothing about
            // dialects. If the host has gone, that is what to report.
            Err(e) => return Err(self.host_gone(record).await.unwrap_or(e)),
        };
        if output.exit_code == Some(0) {
            return Ok(Some(
                self.finalise_mount_success(record, dialect, start_ms)
                    .await?,
            ));
        }
        // A concurrent / prior host mount may already be active
        // (systemd-mount survives steward restart). Prefer OS
        // truth over continuing the ladder — never clear
        // persisted_vers or publish Failed over a live mount.
        if (self.mount_point_check)(&record.mount_root) {
            return Ok(Some(
                self.adopt_existing_os_mount(record, start_ms).await?,
            ));
        }
        let unit_stderr =
            self.fetch_mount_unit_stderr(&record.mount_root).await;
        let helper_stderr =
            String::from_utf8_lossy(&output.stderr).into_owned();
        let (kind, classify_stderr) = classify_mount_failure(
            output.exit_code,
            &helper_stderr,
            &unit_stderr,
            &record.mount_root,
            is_cifs_auth_refusal,
        );
        *last_error = classify_stderr.clone();
        match kind {
            MountFailureKind::AuthRefused => {
                Err(MountError::AuthenticationRefused {
                    id: record.share_id.clone(),
                    exit_code: output.exit_code,
                    stderr: classify_stderr,
                })
            }
            MountFailureKind::DirectoryMissing => {
                Err(MountError::MountDirectoryMissing {
                    id: record.share_id.clone(),
                    mount_root: record.mount_root.clone(),
                    reason: classify_stderr,
                })
            }
            // Not a refusal and not a missing mount point. Ask the
            // host before the ladder takes its next step: a server
            // that went away mid-ladder has not refused a dialect.
            MountFailureKind::Other => match self.host_gone(record).await {
                Some(gone) => Err(gone),
                None => Ok(None),
            },
        }
    }

    /// Read the transient systemd .mount unit's recent journal
    /// entries to get the real mount.cifs / mount.nfs stderr.
    /// `systemd-mount` returns an opaque "Job failed. See
    /// journalctl -xe for details." on any mount failure — the
    /// real reason (auth refused / ENOENT / dialect mismatch) is
    /// buried in the unit's journal. This helper fetches those
    /// lines so the auth-refused and directory-missing detectors
    /// can classify the failure correctly.
    ///
    /// Returns an empty string when the runtime is NOT using
    /// systemd-mount (test environments with a mocked `mount`
    /// executor) or when journalctl is unavailable / not
    /// readable, so the caller falls back to whatever stderr the
    /// executor itself produced.
    async fn fetch_mount_unit_stderr(&self, mount_root: &Path) -> String {
        if !self.uses_systemd_mount() {
            return String::new();
        }
        let unit = systemd_mount_unit_name(mount_root);
        let out = tokio::process::Command::new("journalctl")
            .args([
                "--no-pager",
                "-u",
                &unit,
                "-n",
                "30",
                "--since",
                "1 minute ago",
            ])
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => {
                String::from_utf8_lossy(&o.stdout).into_owned()
            }
            _ => String::new(),
        }
    }

    /// True when the runtime is wired to invoke systemd-mount
    /// (either directly as the mount program or through the
    /// sudo wrapper). Guards the journal-fetch fallback so test
    /// fixtures with a mocked `MountExecutor` don't accidentally
    /// shell out to real `journalctl`.
    fn uses_systemd_mount(&self) -> bool {
        self.mount_program.contains("systemd-mount")
            || self
                .mount_wrapper_args
                .iter()
                .any(|a| a.contains("systemd-mount"))
    }

    /// Ensure the per-share mount directory exists. The plugin's
    /// service identity owns the NAS root (`/var/lib/evo/music/NAS`)
    /// by installer contract, so `create_dir_all` on a child of
    /// the root needs no elevation on production hosts.
    ///
    /// A create failure here is NOT fatal at this call site —
    /// the mount helper will surface the ENOENT with more
    /// operator-useful context (which dialect, which mount
    /// helper), and `mount_cifs` / `mount_nfs` translate that
    /// stderr into [`MountError::MountDirectoryMissing`]. Logging
    /// the create failure at WARN keeps the operator-diagnosable
    /// signal on the tracing surface without duplicating the
    /// error surface. The mock executors used in unit tests
    /// never actually touch the mount root, so the create failure
    /// is silently ignored there and the test's mock "success"
    /// path proceeds unchanged.
    fn ensure_mount_directory(&self, share_id: &ShareId, mount_root: &Path) {
        if let Err(e) = std::fs::create_dir_all(mount_root) {
            tracing::warn!(
                plugin = crate::PLUGIN_NAME,
                share_id = %share_id.0,
                mount_root = %mount_root.display(),
                error = %e,
                "network.shares mount directory create failed; \
                 mount helper will surface ENOENT if the directory is truly absent"
            );
        }
    }

    /// Prepend the runtime's configured `mount_wrapper_args` to a
    /// mount-args vector. When wrapping is off, the returned
    /// vector equals the input.
    fn wrap_mount_args(&self, mount_args: Vec<String>) -> Vec<String> {
        let mut full = self.mount_wrapper_args.clone();
        full.extend(mount_args);
        full
    }

    /// Same shape as [`Self::wrap_mount_args`] for umount.
    fn wrap_umount_args(&self, umount_args: Vec<String>) -> Vec<String> {
        let mut full = self.umount_wrapper_args.clone();
        full.extend(umount_args);
        full
    }

    /// Force argv: USB mechanic. Never wraps `systemd-umount`.
    fn force_detach_invocation(
        &self,
        mount_root: &Path,
    ) -> (String, Vec<String>) {
        let mut argv = build_force_detach_argv(mount_root);
        if self.umount_program == "sudo" {
            let mut args = vec!["-n".to_string()];
            args.extend(argv);
            ("sudo".to_string(), args)
        } else {
            let program = argv.remove(0);
            (program, argv)
        }
    }

    /// Disconnect (`force = false`) or USB-parity Force (`force = true`).
    /// Record that the operator asked for this share to be
    /// detached, so the remount cadence leaves it alone until
    /// they ask for it back.
    ///
    /// Reconnect spends the memory: any Mounting / Mounted
    /// transition clears it.
    async fn remember_operator_detach(&self, share_id: &ShareId) {
        let mut g = self.share_states.lock().await;
        if let Some(entry) = g.get_mut(share_id) {
            entry.operator_detached = true;
        }
    }

    async fn unmount_share_ex(
        &self,
        share_id: &ShareId,
        force: bool,
    ) -> Result<(), MountError> {
        let record = {
            let g = self.inner.lock().await;
            g.state.find(share_id).cloned().ok_or_else(|| {
                MountError::ShareNotFound {
                    id: share_id.clone(),
                }
            })?
        };
        await_mpd_release(&record.mount_root).await;
        let (umount_program, args) = if force {
            self.force_detach_invocation(&record.mount_root)
        } else {
            let lazy = matches!(record.fstype, FsType::Cifs)
                && umount_flag_l_is_lazy(effective_umount_program(
                    &self.umount_program,
                    &self.umount_wrapper_args,
                ));
            (
                self.umount_program.clone(),
                self.wrap_umount_args(build_umount_args(
                    &record.mount_root,
                    lazy,
                )),
            )
        };
        let output = self
            .executor
            .run(&umount_program, &args, self.mount_timeout_ms)
            .await?;
        let result = if output.exit_code == Some(0) {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            // systemd-umount renders the kernel's EBUSY as an opaque
            // job failure, so the wording alone cannot say busy. A
            // job failure with the mount still in place is busy; the
            // same failure with the mount gone is not.
            let busy = is_busy_stderr(&stderr)
                || (is_opaque_job_failure(&stderr)
                    && (self.mount_point_check)(&record.mount_root));
            if !force && busy {
                let probe = Arc::clone(&self.holder_probe);
                let root = record.mount_root.clone();
                let holders = tokio::task::spawn_blocking(move || probe(&root))
                    .await
                    .unwrap_or_default();
                Err(MountError::Busy {
                    id: share_id.clone(),
                    holders,
                })
            } else {
                Err(MountError::MountFailed {
                    id: share_id.clone(),
                    exit_code: output.exit_code,
                    stderr,
                })
            }
        };
        match &result {
            Ok(()) => {
                self.set_share_state(
                    share_id,
                    MountState::Unmounted,
                    None,
                    None,
                )
                .await;
                trigger_mpd_update_best_effort(&record.mount_root);
                self.publish_share_event(ShareEvent::unmounted(
                    &record,
                    (self.now_fn)(),
                ))
                .await;
            }
            Err(e) => {
                if (self.mount_point_check)(&record.mount_root) {
                    let negotiated = {
                        let g = self.share_states.lock().await;
                        g.get(share_id).and_then(|e| e.negotiated_vers.clone())
                    };
                    self.set_share_state(
                        share_id,
                        MountState::Mounted,
                        None,
                        negotiated,
                    )
                    .await;
                } else {
                    self.set_share_failed(share_id, e).await;
                }
                self.publish_share_event(ShareEvent::unmount_failed(
                    &record,
                    format!("{e}"),
                    (self.now_fn)(),
                ))
                .await;
            }
        }
        result
    }

    /// Stage a credentials file at `<state_dir>/.mount-creds-<share_id>`
    /// containing `username=` / `password=` / `domain=` lines
    /// mount.cifs consumes via `credentials=<path>`. Returns
    /// `Ok(None)` for Guest / KeyFile records (no file to stage).
    /// The returned guard deletes the file on drop; the mount
    /// path calls it explicitly at the end of `mount_cifs`.
    async fn stage_mount_credentials_file(
        &self,
        record: &ShareRecord,
    ) -> Result<Option<MountCredentialsFileGuard>, MountError> {
        let Credentials::UserPassword {
            username,
            credential_key,
            domain,
        } = &record.credentials
        else {
            return Ok(None);
        };
        let bytes = self
            .credentials
            .fetch_password(credential_key)
            .await
            .ok_or_else(|| MountError::CredentialMissing {
                key: credential_key.clone(),
            })?;
        let password = String::from_utf8(bytes).map_err(|e| {
            MountError::CredentialMissing {
                key: format!("{credential_key} (non-utf8 payload: {e})"),
            }
        })?;
        let body = compose_cifs_credentials_file(
            username,
            &password,
            domain.as_deref(),
        );
        let state_dir = {
            let g = self.inner.lock().await;
            g.path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."))
        };
        let path =
            state_dir.join(format!(".mount-creds-{}", record.share_id.0));
        let path_clone = path.clone();
        let body_bytes = body.into_bytes();
        tokio::task::spawn_blocking(move || -> Result<(), io::Error> {
            std::fs::write(&path_clone, body_bytes)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perms = std::fs::Permissions::from_mode(0o600);
                std::fs::set_permissions(&path_clone, perms)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| {
            MountError::SubprocessIo(format!(
                "stage credentials file task panicked: {e}"
            ))
        })?
        .map_err(|e| {
            MountError::SubprocessIo(format!("stage credentials file: {e}"))
        })?;
        Ok(Some(MountCredentialsFileGuard(path)))
    }

    async fn finalise_mount_success(
        &self,
        record: &ShareRecord,
        dialect: &str,
        start_ms: u64,
    ) -> Result<MountReport, MountError> {
        let now_ms = (self.now_fn)();
        let mut g = self.inner.lock().await;
        if let Some(r) = g.state.find_mut(&record.share_id) {
            r.persisted_vers = Some(dialect.to_string());
            r.last_mounted_at_ms = Some(now_ms as i64);
        }
        g.state.save(&g.path)?;
        Ok(MountReport {
            share_id: record.share_id.clone(),
            mount_root: record.mount_root.clone(),
            negotiated_version: Some(dialect.to_string()),
            elapsed_ms: now_ms.saturating_sub(start_ms),
        })
    }

    /// Adopt a host-namespace mount that is already active for
    /// `record.mount_root` (typically a `systemd-mount` unit that
    /// survived steward restart). Restores `persisted_vers` from
    /// the live mount options when the on-disk record lost it
    /// (e.g. a prior false-Failed ladder cleared it).
    ///
    /// Does not invoke the mount helper.
    async fn adopt_existing_os_mount(
        &self,
        record: &ShareRecord,
        start_ms: u64,
    ) -> Result<MountReport, MountError> {
        let proc = read_host_proc_mounts();
        let vers = match record.fstype {
            FsType::Cifs => {
                parse_cifs_version_from_proc_mounts(&proc, &record.mount_root)
            }
            FsType::Nfs => {
                parse_nfs_version_from_proc_mounts(&proc, &record.mount_root)
            }
        }
        .or_else(|| record.persisted_vers.clone());

        let now_ms = (self.now_fn)();
        if record.fstype == FsType::Cifs {
            if let Some(ref v) = vers {
                let mut g = self.inner.lock().await;
                if let Some(r) = g.state.find_mut(&record.share_id) {
                    if r.persisted_vers.as_deref() != Some(v.as_str()) {
                        r.persisted_vers = Some(v.clone());
                    }
                    r.last_mounted_at_ms = Some(now_ms as i64);
                }
                if let Err(e) = g.state.save(&g.path) {
                    tracing::warn!(
                        plugin = crate::PLUGIN_NAME,
                        share_id = %record.share_id,
                        error = %e,
                        "adopt_existing_os_mount: persisted_vers save failed; \
                         subject state will still report Mounted"
                    );
                }
            }
        }

        tracing::info!(
            plugin = crate::PLUGIN_NAME,
            share_id = %record.share_id,
            mount_root = %record.mount_root.display(),
            negotiated_vers = ?vers,
            "adopted existing host-namespace mount as Mounted"
        );

        Ok(MountReport {
            share_id: record.share_id.clone(),
            mount_root: record.mount_root.clone(),
            negotiated_version: vers,
            elapsed_ms: now_ms.saturating_sub(start_ms),
        })
    }

    /// Walk configured shares and make the recorded state agree
    /// with the host mount table, in both directions.
    ///
    /// Upward: a share whose `mount_root` is already active is
    /// adopted, so an OS mount that survived a restart is not
    /// re-mounted underneath itself.
    ///
    /// Downward: a share recorded `Mounted` whose mount point is
    /// no longer in the table is marked `Unmounted` with a reason
    /// saying so. Without this the subject keeps claiming a share
    /// is mounted after the cable came out or the NAS went away,
    /// and the operator is told a working library is there while
    /// every read fails. `Unmounted` is also where the remount
    /// pass looks, so a mount that vanished for a transient
    /// reason comes back on its own.
    ///
    /// `Mounting` is left alone in both directions. The mount
    /// point legitimately does not exist yet while the helper is
    /// running — marking it down there would flap the subject on
    /// every reconcile that lands mid-attempt.
    ///
    /// Filesystem-agnostic: NFS and CIFS both reconcile from the
    /// same mount-table truth.
    ///
    /// Safe to call before the subject publisher is attached
    /// (updates the in-memory state map so the initial announce
    /// carries OS truth).
    pub async fn reconcile_os_mount_states(&self) {
        let records: Vec<ShareRecord> = {
            let g = self.inner.lock().await;
            g.state.shares.clone()
        };
        for record in records {
            let recorded = {
                let g = self.share_states.lock().await;
                g.get(&record.share_id).map(|e| e.state)
            };
            if !(self.mount_point_check)(&record.mount_root) {
                // The OS says this path is not a mount point.
                // Only a share we are claiming is Mounted needs
                // correcting; Mounting is in flight, and the
                // other states already agree.
                if recorded == Some(MountState::Mounted) {
                    tracing::info!(
                        plugin = crate::PLUGIN_NAME,
                        share_id = %record.share_id,
                        mount_root = %record.mount_root.display(),
                        "mount point vanished; marking share unmounted"
                    );
                    self.set_share_state(
                        &record.share_id,
                        MountState::Unmounted,
                        Some(format!(
                            "mount point {} is no longer present in the \
                             host mount table",
                            record.mount_root.display()
                        )),
                        None,
                    )
                    .await;
                    self.publish_share_event(ShareEvent::unmounted(
                        &record,
                        (self.now_fn)(),
                    ))
                    .await;
                }
                continue;
            }
            if recorded == Some(MountState::Mounted) {
                continue;
            }
            if recorded == Some(MountState::Mounting) {
                // A mount is in flight against this path. Let it
                // finish and record its own outcome.
                continue;
            }
            let start_ms = (self.now_fn)();
            match self.adopt_existing_os_mount(&record, start_ms).await {
                Ok(report) => {
                    self.set_share_state(
                        &record.share_id,
                        MountState::Mounted,
                        None,
                        report.negotiated_version,
                    )
                    .await;
                }
                Err(e) => {
                    tracing::warn!(
                        plugin = crate::PLUGIN_NAME,
                        share_id = %record.share_id,
                        error = %e,
                        "reconcile_os_mount_states: adopt failed"
                    );
                }
            }
        }
    }

    async fn clear_persisted_vers(
        &self,
        share_id: &ShareId,
    ) -> Result<(), SharesStateError> {
        let mut g = self.inner.lock().await;
        if let Some(r) = g.state.find_mut(share_id) {
            r.persisted_vers = None;
        }
        g.state.save(&g.path)?;
        Ok(())
    }

    /// NFS mount execution: single attempt (kernel negotiates
    /// version server-side). Post-success, reads /proc/mounts to
    /// surface the negotiated version for operator display; the
    /// record's [`ShareRecord::persisted_vers`] stays `None` for
    /// NFS since the kernel renegotiates on every mount.
    async fn mount_nfs(
        &self,
        record: &ShareRecord,
        start_ms: u64,
    ) -> Result<MountReport, MountError> {
        let args = self.wrap_mount_args(build_nfs_mount_args(record));
        let output = match self
            .executor
            .run(&self.mount_program, &args, self.mount_timeout_ms)
            .await
        {
            Ok(output) => output,
            // As on the CIFS path: a timed-out attempt against a
            // host that has gone is an unreachable host.
            Err(e) => return Err(self.host_gone(record).await.unwrap_or(e)),
        };
        if output.exit_code != Some(0) {
            // Fetch the transient .mount unit's journal for the
            // real mount.nfs stderr — systemd-mount returns
            // opaque "Job failed" text. Same rationale as CIFS.
            let unit_stderr =
                self.fetch_mount_unit_stderr(&record.mount_root).await;
            let stderr_owned =
                String::from_utf8_lossy(&output.stderr).into_owned();
            // Same combiner as CIFS: the unit journal never hides
            // the helper's words. NFS already asked the auth
            // question first and still does.
            let (kind, classify_stderr) = classify_mount_failure(
                output.exit_code,
                &stderr_owned,
                &unit_stderr,
                &record.mount_root,
                |_exit, stderr| is_nfs_auth_refusal(stderr),
            );
            // Same ENOENT short-circuit as the CIFS path: if the
            // mount root doesn't exist, mount.nfs errors at
            // chdir before touching the network. Report as
            // MountDirectoryMissing, not MountFailed.
            // A server that refused this client will refuse it
            // again in five minutes. Raise the same typed refusal
            // the CIFS path raises so the remount pass leaves it
            // alone instead of re-probing on every tick.
            return match kind {
                MountFailureKind::AuthRefused => {
                    Err(MountError::AuthenticationRefused {
                        id: record.share_id.clone(),
                        exit_code: output.exit_code,
                        stderr: classify_stderr,
                    })
                }
                MountFailureKind::DirectoryMissing => {
                    Err(MountError::MountDirectoryMissing {
                        id: record.share_id.clone(),
                        mount_root: record.mount_root.clone(),
                        reason: classify_stderr,
                    })
                }
                // The single attempt failed for no reason it names.
                // If the host has stopped answering, say that: the
                // short poll brings the share back when it returns.
                MountFailureKind::Other => match self.host_gone(record).await {
                    Some(gone) => Err(gone),
                    None => Err(MountError::MountFailed {
                        id: record.share_id.clone(),
                        exit_code: output.exit_code,
                        stderr: classify_stderr,
                    }),
                },
            };
        }
        // Best-effort read of /proc/mounts for the negotiated
        // version. Absent /proc/mounts (test envs, non-Linux)
        // yields None — the mount itself succeeded, only the
        // operator-visible version display degrades.
        let negotiated_version = std::fs::read_to_string("/proc/mounts")
            .ok()
            .and_then(|contents| {
                parse_nfs_version_from_proc_mounts(
                    &contents,
                    &record.mount_root,
                )
            });
        let now_ms = (self.now_fn)();
        let mut g = self.inner.lock().await;
        if let Some(r) = g.state.find_mut(&record.share_id) {
            r.last_mounted_at_ms = Some(now_ms as i64);
        }
        g.state.save(&g.path)?;
        Ok(MountReport {
            share_id: record.share_id.clone(),
            mount_root: record.mount_root.clone(),
            negotiated_version,
            elapsed_ms: now_ms.saturating_sub(start_ms),
        })
    }
}

// --------------------------------------------------------------
// Subject-publisher wiring (Ship 2f)
// --------------------------------------------------------------

impl NetworkSharesRuntime {
    /// Attach a [`SubjectAnnouncer`]. Called once at wiring time
    /// (steward construction, before plugins start loading).
    ///
    /// On attach:
    ///
    /// 1. Announces the `system_network_shares_configured`
    ///    singleton with the current record set.
    /// 2. Announces the `system_network_shares_discovered`
    ///    singleton with the current (usually empty) cache.
    /// 3. Announces one `network_share_state` subject per
    ///    persisted share, with the record's seeded
    ///    [`MountState::Unmounted`] state.
    ///
    /// After this call, every CRUD / mount / unmount / discovery
    /// transition schedules a fire-and-forget republish.
    /// Announce failures propagate; downstream republish failures
    /// log at debug and do not propagate (the next transition's
    /// envelope carries ground truth).
    pub async fn attach_subject_publisher(
        &self,
        announcer: Arc<dyn SubjectAnnouncer>,
    ) -> Result<(), evo_plugin_sdk::contract::ReportError> {
        // Adopt host-namespace mounts that survived steward
        // restart BEFORE the initial subject announce so the UI
        // never flashes Failed/Unmounted over a live mount.
        self.reconcile_os_mount_states().await;

        let configured_envelope = self.compose_configured_envelope().await;
        let discovered_envelope = self.compose_discovered_envelope().await;
        let per_share_envelopes =
            self.compose_all_share_state_envelopes().await;

        announcer
            .announce(SubjectAnnouncement {
                subject_type: CONFIGURED_SUBJECT_TYPE.to_string(),
                addressings: vec![configured_singleton_addressing()],
                claims: Vec::new(),
                state: envelope_to_json(&configured_envelope),
                announced_at: SystemTime::now(),
            })
            .await?;
        announcer
            .announce(SubjectAnnouncement {
                subject_type: DISCOVERED_SUBJECT_TYPE.to_string(),
                addressings: vec![discovered_singleton_addressing()],
                claims: Vec::new(),
                state: envelope_to_json(&discovered_envelope),
                announced_at: SystemTime::now(),
            })
            .await?;
        for envelope in &per_share_envelopes {
            announcer
                .announce(SubjectAnnouncement {
                    subject_type: SHARE_STATE_SUBJECT_TYPE.to_string(),
                    addressings: vec![share_state_addressing(
                        &envelope.share_id,
                    )],
                    claims: Vec::new(),
                    state: envelope_to_json(envelope),
                    announced_at: SystemTime::now(),
                })
                .await?;
        }
        // Announce the (initially-empty) share-events ring so
        // subscribers can attach before the first lifecycle event
        // and get a consistent seed on `current_state`. Snapshot
        // the ring via the same helper the `list_events` read
        // verb calls (so seed shape and read-verb shape are
        // bit-identical). The snapshot includes any events the
        // runtime buffered before attach (mount attempts started
        // by the boot-sweep can complete before the announcer is
        // wired if the framework's plugin-load ordering differs
        // from the shares plugin's expectation).
        let initial_events_envelope = self.compose_share_events_envelope();
        announcer
            .announce(SubjectAnnouncement {
                subject_type: SHARE_EVENTS_SUBJECT_TYPE.to_string(),
                addressings: vec![share_events_singleton_addressing()],
                claims: Vec::new(),
                state: envelope_to_json(&initial_events_envelope),
                announced_at: SystemTime::now(),
            })
            .await?;

        let mut slot = self.publisher.lock().expect(
            "NetworkSharesRuntime publisher slot mutex poisoned at attach",
        );
        *slot = Some(SharesPublisher { announcer });
        Ok(())
    }

    async fn compose_configured_envelope(&self) -> ConfiguredSharesEnvelope {
        let g = self.inner.lock().await;
        ConfiguredSharesEnvelope {
            shares: g.state.shares.clone(),
            last_update_at: SystemTime::now(),
        }
    }

    async fn compose_discovered_envelope(&self) -> DiscoveredNasEnvelope {
        let g = self.discovered.lock().await;
        DiscoveredNasEnvelope {
            nas: g.clone(),
            last_refresh_at: SystemTime::now(),
        }
    }

    async fn compose_all_share_state_envelopes(
        &self,
    ) -> Vec<ShareStateEnvelope> {
        let g = self.share_states.lock().await;
        g.iter().map(|(id, e)| e.to_envelope(id)).collect()
    }

    /// Snapshot the `network_share_events` ring into a
    /// [`ShareEventsEnvelope`]. Shared by the initial subject
    /// announce (so subscribers get a seed on `current_state`)
    /// AND by the `network.share.list_events` read verb (so a
    /// freshly-loaded UI page sees the historical ring before
    /// its subscribe callback fires the first live event).
    ///
    /// The ring is bounded (32 entries at construction — see
    /// [`SHARE_EVENTS_RING_CAPACITY`]), so the clone is cheap.
    /// The snapshot is taken under the ring's mutex so a
    /// concurrent `publish_share_event` does not interleave.
    pub(crate) fn compose_share_events_envelope(&self) -> ShareEventsEnvelope {
        let guard = self
            .share_events_ring
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ShareEventsEnvelope {
            events: guard.iter().cloned().collect(),
            last_update_at: SystemTime::now(),
        }
    }

    fn take_publisher(&self) -> Option<Arc<dyn SubjectAnnouncer>> {
        let slot = self.publisher.lock().expect(
            "NetworkSharesRuntime publisher slot mutex poisoned at read",
        );
        slot.as_ref().map(|p| Arc::clone(&p.announcer))
    }

    /// Push a share-lifecycle event onto the bounded ring and
    /// schedule a republish of the `network_share_events`
    /// singleton. Best-effort: the ring push is synchronous
    /// (nanoseconds); the republish is fire-and-forget so a slow
    /// steward never stalls the caller.
    ///
    /// Async because it composes cleanly with the mount / unmount
    /// call sites (already async) and lets a future test path
    /// await the publish without introducing a second event
    /// channel. The current body performs no `.await` beyond the
    /// tokio spawn but retaining `async` keeps the seam open.
    pub(crate) async fn publish_share_event(&self, event: ShareEvent) {
        let snapshot: Vec<ShareEvent> = {
            let mut guard = self.share_events_ring.lock().unwrap_or_else(|e| {
                // Poison recovery: keep the ring semantically
                // useful even if a prior push panicked; the
                // events themselves are best-effort telemetry.
                e.into_inner()
            });
            while guard.len() >= SHARE_EVENTS_RING_CAPACITY {
                guard.pop_front();
            }
            guard.push_back(event);
            guard.iter().cloned().collect()
        };
        let envelope = ShareEventsEnvelope {
            events: snapshot,
            last_update_at: SystemTime::now(),
        };
        let Some(announcer) = self.take_publisher() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            let state = envelope_to_json(&envelope);
            if let Err(e) = announcer
                .update_state(share_events_singleton_addressing(), state)
                .await
            {
                tracing::debug!(
                    error = %e,
                    "network_share_events republish failed"
                );
            }
        });
    }

    fn schedule_republish_configured(
        &self,
        envelope: ConfiguredSharesEnvelope,
    ) {
        let Some(announcer) = self.take_publisher() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            let state = envelope_to_json(&envelope);
            if let Err(e) = announcer
                .update_state(configured_singleton_addressing(), state)
                .await
            {
                tracing::debug!(
                    error = %e,
                    "system_network_shares_configured republish failed"
                );
            }
        });
    }

    fn schedule_republish_discovered(&self, envelope: DiscoveredNasEnvelope) {
        let Some(announcer) = self.take_publisher() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            let state = envelope_to_json(&envelope);
            if let Err(e) = announcer
                .update_state(discovered_singleton_addressing(), state)
                .await
            {
                tracing::debug!(
                    error = %e,
                    "system_network_shares_discovered republish failed"
                );
            }
        });
    }

    fn schedule_announce_share_state(&self, envelope: ShareStateEnvelope) {
        let Some(announcer) = self.take_publisher() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let addressing = share_state_addressing(&envelope.share_id);
        handle.spawn(async move {
            let announcement = SubjectAnnouncement {
                subject_type: SHARE_STATE_SUBJECT_TYPE.to_string(),
                addressings: vec![addressing],
                claims: Vec::new(),
                state: envelope_to_json(&envelope),
                announced_at: SystemTime::now(),
            };
            if let Err(e) = announcer.announce(announcement).await {
                tracing::debug!(
                    error = %e,
                    "network_share_state announce failed"
                );
            }
        });
    }

    fn schedule_republish_share_state(&self, envelope: ShareStateEnvelope) {
        let Some(announcer) = self.take_publisher() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let addressing = share_state_addressing(&envelope.share_id);
        handle.spawn(async move {
            let state = envelope_to_json(&envelope);
            if let Err(e) = announcer.update_state(addressing, state).await {
                tracing::debug!(
                    error = %e,
                    "network_share_state republish failed"
                );
            }
        });
    }

    fn schedule_retract_share_state(&self, share_id: ShareId) {
        let Some(announcer) = self.take_publisher() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let addressing = share_state_addressing(&share_id);
        handle.spawn(async move {
            if let Err(e) = announcer
                .retract(addressing, Some("share removed".to_string()))
                .await
            {
                tracing::debug!(
                    error = %e,
                    "network_share_state retract failed"
                );
            }
        });
    }

    async fn set_share_state(
        &self,
        share_id: &ShareId,
        state: MountState,
        reason: Option<String>,
        negotiated_vers: Option<String>,
    ) {
        self.set_share_state_classified(
            share_id,
            state,
            reason,
            None,
            negotiated_vers,
        )
        .await;
    }

    /// Record a failure together with whether it is worth
    /// retrying. Split from [`Self::set_share_state`] rather than
    /// widening it, because every other transition has no failure
    /// to classify and passing `None` at a dozen call sites is
    /// how the classification would drift out of step.
    async fn set_share_failed(&self, share_id: &ShareId, e: &MountError) {
        self.set_share_state_classified(
            share_id,
            MountState::Failed,
            Some(format!("{e}")),
            Some(e.failure_class()),
            None,
        )
        .await;
    }

    async fn set_share_state_classified(
        &self,
        share_id: &ShareId,
        state: MountState,
        reason: Option<String>,
        failure_class: Option<FailureClass>,
        negotiated_vers: Option<String>,
    ) {
        let now_ms = (self.now_fn)();
        let envelope_opt = {
            let mut g = self.share_states.lock().await;
            let entry = g.entry(share_id.clone()).or_insert(ShareStateEntry {
                alias: String::new(),
                state,
                reason: None,
                failure_class: None,
                negotiated_vers: None,
                operator_detached: false,
                last_transition_at_ms: now_ms,
            });
            entry.state = state;
            entry.reason = reason;
            // Cleared on every non-failure transition, so a share
            // that mounts after a permanent failure is retryable
            // again if it later drops out.
            entry.failure_class = failure_class;
            entry.negotiated_vers = negotiated_vers;
            // A share that is mounting or mounted is one the
            // operator asked back, so the forced-off memory is
            // spent. Every other transition leaves it alone —
            // in particular the Unmounted that Force itself
            // writes, which is stamped just after this call.
            if matches!(state, MountState::Mounted | MountState::Mounting) {
                entry.operator_detached = false;
            }
            entry.last_transition_at_ms = now_ms;
            Some(entry.to_envelope(share_id))
        };
        if let Some(envelope) = envelope_opt {
            self.schedule_republish_share_state(envelope);
        }
        // The library only watches configured. Share-state
        // Mounted without this tick leaves Browse on Wake: Add
        // already admitted the row Offline, and a later tick
        // that never arrives cannot re-probe.
        if matches!(state, MountState::Mounted | MountState::Unmounted) {
            let configured = self.compose_configured_envelope().await;
            self.schedule_republish_configured(configured);
        }
    }

    async fn seed_share_state_entry(&self, record: &ShareRecord) {
        let now_ms = (self.now_fn)();
        let envelope = {
            let mut g = self.share_states.lock().await;
            let entry = ShareStateEntry {
                alias: record.alias.clone(),
                state: MountState::Unmounted,
                reason: None,
                failure_class: None,
                negotiated_vers: None,
                // A newly added share was never forced off.
                operator_detached: false,
                last_transition_at_ms: now_ms,
            };
            let envelope = entry.to_envelope(&record.share_id);
            g.insert(record.share_id.clone(), entry);
            envelope
        };
        self.schedule_announce_share_state(envelope);
    }

    async fn update_share_state_alias(&self, share_id: &ShareId, alias: &str) {
        let envelope_opt = {
            let mut g = self.share_states.lock().await;
            g.get_mut(share_id).map(|entry| {
                entry.alias = alias.to_string();
                entry.to_envelope(share_id)
            })
        };
        if let Some(envelope) = envelope_opt {
            self.schedule_republish_share_state(envelope);
        }
    }

    async fn drop_share_state_entry(&self, share_id: &ShareId) {
        {
            let mut g = self.share_states.lock().await;
            g.remove(share_id);
        }
        self.schedule_retract_share_state(share_id.clone());
    }
}

fn envelope_to_json<T: Serialize>(envelope: &T) -> serde_json::Value {
    serde_json::to_value(envelope)
        .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()))
}

// --------------------------------------------------------------
// Mount lifecycle (Ship 2g)
// --------------------------------------------------------------

/// How long boot-mount waits for the network to reach L3 before
/// giving up on this pass (60 seconds).
///
/// Giving up is not a failure: the remount task runs on its own
/// cadence and picks the shares up once the link is there. This
/// bound exists so the boot task does not sit forever on a device
/// that has no network at all.
pub const DEFAULT_L3_WAIT_MS: u64 = 60 * 1_000;

/// Interval between L3 checks while boot-mount is waiting.
const L3_POLL_INTERVAL_MS: u64 = 500;

/// Asks whether the device has L3 connectivity — a carrier and an
/// address. Injected so the runtime does not have to know how
/// that fact is published, and so the tests can drive both
/// answers without a network.
///
/// Deliberately not `internet_reachable`: a NAS on the LAN is
/// reachable with no route to the internet at all, and gating
/// mounts on a captive portal or a DNS probe would strand a
/// perfectly good local share.
pub type L3Gate =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// Default cadence for the background remount task (5 minutes).
/// Every tick, the runtime walks its per-share state map and
/// retries the shares in [`MountState::Failed`] or
/// [`MountState::Unmounted`] whose failure could clear on its own
/// — matches the volumio-evo reference 5-min re-mount cadence.
/// A refused credential is not retried on this cadence; see
/// [`FailureClass`].
pub const DEFAULT_REMOUNT_CADENCE_MS: u64 = 5 * 60 * 1_000;

/// Cadence for polling shares whose host has not answered
/// (5 seconds).
///
/// Separate from [`DEFAULT_REMOUNT_CADENCE_MS`] because the two
/// waits mean different things. A dialect failure, a bad option,
/// a busy server — those are answers, and re-asking every few
/// seconds is a storm against a NAS that already replied. A host
/// that has not answered has given no answer to respect, the
/// question costs one refused connection, and the operator who
/// just switched their NAS on is standing in front of the device
/// waiting for the share to appear.
pub const DEFAULT_UNREACHABLE_POLL_MS: u64 = 5_000;

/// How long a share with no recorded failure must have stayed that
/// way before the short poll takes it.
///
/// Three gestures leave a share in that state for a moment before
/// their own next step: Disconnect writes Unmounted before it marks
/// the share as the operator's, an edit unmounts before it mounts
/// again, and Add records the share before it mounts it. The poll
/// must not step in between. Shorter than the poll cadence, so a
/// mount found gone on one pass is taken on the next.
const CLASSLESS_POLL_GRACE_MS: u64 = 2_000;

/// Default cadence for the background discovery task (5 minutes).
/// Aligns with the operator-widgets contract's
/// `network.discovered.nas.card.list` refresh policy.
pub const DEFAULT_DISCOVERY_CADENCE_MS: u64 = 5 * 60 * 1_000;

/// Per-share boot-mount outcome.
#[derive(Debug)]
pub struct BootMountOutcome {
    /// The share that was attempted.
    pub share_id: ShareId,
    /// The mount result — either a full [`MountReport`] on success
    /// or the [`MountError`] that ended the attempt.
    pub result: Result<MountReport, MountError>,
}

impl BootMountOutcome {
    /// Whether the mount succeeded.
    pub fn is_ok(&self) -> bool {
        self.result.is_ok()
    }
}

/// Aggregate outcome of a boot-mount sweep.
#[derive(Debug, Default)]
pub struct BootMountReport {
    /// One entry per configured share, in the configured order.
    pub outcomes: Vec<BootMountOutcome>,
}

impl BootMountReport {
    /// Count shares that mounted successfully.
    pub fn success_count(&self) -> usize {
        self.outcomes.iter().filter(|o| o.is_ok()).count()
    }

    /// Count shares that failed to mount.
    pub fn failure_count(&self) -> usize {
        self.outcomes.iter().filter(|o| !o.is_ok()).count()
    }
}

impl NetworkSharesRuntime {
    /// Wait for the device to reach L3, up to the configured
    /// bound. Returns whether it got there.
    ///
    /// No gate installed means yes immediately — a runtime built
    /// without one behaves as it always did.
    async fn await_l3(&self) -> bool {
        let Some(gate) = self.l3_gate.as_ref() else {
            return true;
        };
        if gate().await {
            return true;
        }
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(self.l3_wait_ms);
        while std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(
                L3_POLL_INTERVAL_MS,
            ))
            .await;
            if gate().await {
                return true;
            }
        }
        false
    }

    /// Attempt to mount every configured share. Runs
    /// sequentially (not concurrently) — CIFS probe ladders can
    /// take up to 150 s each and firing them concurrently would
    /// swamp weak targets like the Pi 5. On operator-visible
    /// startup surfaces the sequential progression also renders
    /// cleaner. Publishes per-share state transitions via the
    /// Ship 2f subject substrate.
    ///
    /// Waits for L3 first when a gate is installed, and mounts
    /// nothing if the link never arrives within the bound.
    pub async fn boot_mount_all(&self) -> BootMountReport {
        // Mounting before the link is up spends the whole CIFS
        // dialect ladder failing against a host that is not
        // reachable yet, marks every share Failed, and leaves the
        // operator looking at a broken library on a device that
        // was merely booting faster than its network.
        //
        // Waiting costs nothing: this runs detached, so plugin
        // readiness is not behind it, and giving up after the
        // bound is safe because the remount task picks the shares
        // up on its own cadence.
        if !self.await_l3().await {
            tracing::warn!(
                plugin = crate::PLUGIN_NAME,
                waited_ms = self.l3_wait_ms,
                "no L3 connectivity; skipping boot mount. Shares will \
                 mount from the short poll once their host answers"
            );
            self.boot_sweep_done
                .store(true, std::sync::atomic::Ordering::Release);
            return BootMountReport {
                outcomes: Vec::new(),
            };
        }
        // Reconcile first so already-active host mounts become
        // Mounted before we spend probe-ladder budget on them.
        self.reconcile_os_mount_states().await;

        let ids: Vec<ShareId> = {
            let g = self.inner.lock().await;
            g.state.shares.iter().map(|r| r.share_id.clone()).collect()
        };
        let mut outcomes = Vec::with_capacity(ids.len());
        for share_id in ids {
            // Skip shares reconcile (or a prior boot attempt)
            // already marked Mounted — mount_share would also
            // short-circuit, but avoiding the call keeps the
            // boot report honest about "attempted".
            let already_mounted = {
                let g = self.share_states.lock().await;
                matches!(
                    g.get(&share_id).map(|e| &e.state),
                    Some(MountState::Mounted)
                )
            };
            if already_mounted {
                let report = {
                    let g = self.inner.lock().await;
                    let record = g.state.find(&share_id);
                    MountReport {
                        share_id: share_id.clone(),
                        mount_root: record
                            .map(|r| r.mount_root.clone())
                            .unwrap_or_default(),
                        negotiated_version: record
                            .and_then(|r| r.persisted_vers.clone()),
                        elapsed_ms: 0,
                    }
                };
                outcomes.push(BootMountOutcome {
                    share_id,
                    result: Ok(report),
                });
                continue;
            }
            let result = self.mount_share(&share_id).await;
            outcomes.push(BootMountOutcome { share_id, result });
        }
        self.boot_sweep_done
            .store(true, std::sync::atomic::Ordering::Release);
        BootMountReport { outcomes }
    }

    /// Retry the shares waiting on a host that has not answered,
    /// and take the shares nothing has attempted yet.
    ///
    /// Runs on its own short cadence so a NAS coming back is
    /// noticed in seconds rather than at the next remount tick.
    /// It is affordable because `mount_share` asks the host first:
    /// a host that does not answer costs one refused connection —
    /// no dialect ladder, no subprocess, no credential work — and
    /// records [`FailureClass::Unreachable`].
    ///
    /// Two kinds of share are taken:
    ///
    /// - [`FailureClass::Unreachable`]: waiting on its host.
    /// - No recorded class, not forced off by the operator: seeded
    ///   at load and never attempted because boot gave up waiting
    ///   for L3, or found unmounted by the mount table. Taken only
    ///   once the boot sweep is done, which attempts every share
    ///   itself, and only after `CLASSLESS_POLL_GRACE_MS` in that
    ///   state. One attempt classifies the share, and from then on
    ///   it follows its class.
    ///
    /// Every other class keeps the remount cadence. A share whose
    /// host answered and refused a dialect is not asked again every
    /// few seconds.
    pub async fn unreachable_poll_pass(&self) -> Vec<BootMountOutcome> {
        // Adopt any host mounts that came back first, exactly as
        // the remount pass does: a share whose OS mount is live
        // must not sit in a retry set.
        self.reconcile_os_mount_states().await;

        let boot_done = self
            .boot_sweep_done
            .load(std::sync::atomic::Ordering::Acquire);
        let now_ms = (self.now_fn)();
        let candidates: Vec<ShareId> = {
            let g = self.share_states.lock().await;
            g.iter()
                .filter(|(_, e)| {
                    matches!(
                        e.state,
                        MountState::Failed | MountState::Unmounted
                    )
                })
                .filter(|(_, e)| match e.failure_class {
                    Some(FailureClass::Unreachable) => true,
                    None => {
                        boot_done
                            && !e.operator_detached
                            && now_ms.saturating_sub(e.last_transition_at_ms)
                                >= CLASSLESS_POLL_GRACE_MS
                    }
                    Some(_) => false,
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut outcomes = Vec::with_capacity(candidates.len());
        for share_id in candidates {
            let result = self.mount_share(&share_id).await;
            outcomes.push(BootMountOutcome { share_id, result });
        }
        outcomes
    }

    /// Retry the shares in [`MountState::Failed`] or
    /// [`MountState::Unmounted`] whose last failure could plausibly
    /// clear on its own, on the remount cadence.
    ///
    /// A [`FailureClass::Permanent`] failure — a refused password
    /// above all — is left alone: it will not mount because the
    /// cadence ticked, and re-attempting is a credential storm.
    pub async fn remount_retry_pass(&self) -> Vec<BootMountOutcome> {
        // Adopt any host mounts that came back (or survived)
        // before selecting Failed/Unmounted candidates — a share
        // whose OS mount is live must not stay in the Failed
        // retry set.
        self.reconcile_os_mount_states().await;

        let candidates: Vec<ShareId> = {
            let g = self.share_states.lock().await;
            g.iter()
                .filter(|(_, e)| {
                    matches!(
                        e.state,
                        MountState::Failed | MountState::Unmounted
                    )
                })
                // A share that refused authentication will not
                // start accepting it because five minutes
                // passed. Re-attempting on every tick is a
                // credential storm against someone's NAS, and it
                // buries the real state under identical
                // failures. Entries with no recorded class —
                // a fresh boot, an operator unmount — keep the
                // behaviour they had.
                .filter(|(_, e)| {
                    e.failure_class != Some(FailureClass::Permanent)
                })
                // A share the operator forced off stays off. The
                // cadence exists to bring back what fell over,
                // not to undo a gesture. Reconnect clears it.
                .filter(|(_, e)| !e.operator_detached)
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut outcomes = Vec::with_capacity(candidates.len());
        for share_id in candidates {
            // Ask the host before spending anything on the mount.
            //
            // A share already recorded as waiting on a host that
            // still is not answering has nothing to learn from
            // another mount attempt: the answer is the same, and
            // getting it costs a record clone, a mount-table read,
            // a state write and a republish of the share-state
            // subject. On a cadence, for a NAS that is simply off,
            // that is the glass being repainted with the same
            // failure for as long as the device is powered down.
            //
            // One refused connection replaces all of it, and the
            // mount is re-run on the tick after the host answers.
            if let Some(err) = self.remount_host_still_absent(&share_id).await {
                outcomes.push(BootMountOutcome {
                    share_id,
                    result: Err(err),
                });
                continue;
            }
            let result = self.mount_share(&share_id).await;
            outcomes.push(BootMountOutcome { share_id, result });
        }
        outcomes
    }

    /// Is this share already waiting on a host that still is not
    /// answering?
    ///
    /// Returns the refusal to report, or `None` when the mount
    /// should be attempted.
    ///
    /// Only shares already classified
    /// [`FailureClass::Unreachable`] are held back. A share whose
    /// host has just gone down is not yet recorded that way, so it
    /// goes through the mount once — which is what writes the
    /// classified state that later ticks read. Skipping it on the
    /// first tick would leave the operator looking at whatever the
    /// previous failure was.
    ///
    /// Anything unreadable answers `None` and the mount is
    /// attempted. This exists to spare a pointless attempt against
    /// a known-absent server, not to become a new way to skip one.
    async fn remount_host_still_absent(
        &self,
        share_id: &ShareId,
    ) -> Option<MountError> {
        let already_waiting = {
            let g = self.share_states.lock().await;
            g.get(share_id).and_then(|e| e.failure_class)
                == Some(FailureClass::Unreachable)
        };
        if !already_waiting {
            return None;
        }
        let record = {
            let g = self.inner.lock().await;
            g.state.find(share_id).cloned()?
        };
        let host = record.host.trim().to_string();
        if host.is_empty() {
            return None;
        }
        let port = probe_port_for_fstype(record.fstype);
        if self.host_answers(&host, port).await {
            return None;
        }
        Some(MountError::HostUnreachable { host, port })
    }

    /// Ask whether `host` answers on `port`, on a blocking thread.
    ///
    /// The production probe resolves the name and connects with a
    /// timeout, and both calls block. Run on an async worker, every
    /// question about an absent NAS would hold that worker for the
    /// whole connect timeout, and the short poll asks every few
    /// seconds. A probe that cannot be run at all is read as no
    /// answer: the share then stays on the short poll, which asks
    /// again, rather than walking a ladder on a guess.
    async fn host_answers(&self, host: &str, port: u16) -> bool {
        let probe = Arc::clone(&self.host_reachable);
        let host = host.to_string();
        tokio::task::spawn_blocking(move || probe(&host, port))
            .await
            .unwrap_or(false)
    }

    /// Has the share's host stopped answering since the attempt
    /// began?
    ///
    /// Asked after a mount attempt fails for any reason other than
    /// a refused credential or a missing mount point. The gate in
    /// `mount_share` asks once, before the first attempt; a NAS
    /// that goes away after that is otherwise reported attempt by
    /// attempt as a dialect or protocol failure, the ladder walks
    /// on, and the share lands on the remount cadence with a
    /// verdict the server never gave. Returns the refusal to report
    /// when the host no longer answers, so the share goes to the
    /// short poll as unreachable instead.
    async fn host_gone(&self, record: &ShareRecord) -> Option<MountError> {
        let host = record.host.trim();
        if host.is_empty() {
            return None;
        }
        let port = probe_port_for_fstype(record.fstype);
        if self.host_answers(host, port).await {
            return None;
        }
        Some(MountError::HostUnreachable {
            host: host.to_string(),
            port,
        })
    }
}

/// Spawn a background task that runs
/// [`NetworkSharesRuntime::remount_retry_pass`] on every `cadence`
/// tick. The task holds a `Weak<NetworkSharesRuntime>` so a
/// dropped runtime terminates the loop. Callers retain the
/// returned `JoinHandle` if they want to `abort()` on shutdown;
/// otherwise dropping it detaches (the task exits when the
/// runtime is dropped).
pub fn spawn_remount_task(
    runtime: Arc<NetworkSharesRuntime>,
    cadence: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    let weak = Arc::downgrade(&runtime);
    drop(runtime);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(cadence);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The first tick fires immediately; skip so callers who
        // want the first retry `cadence` after spawn get that
        // behaviour.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(rt) = weak.upgrade() else { return };
            let _ = rt.remount_retry_pass().await;
        }
    })
}

/// Spawn a background task that polls only the shares waiting on
/// an unanswered host, on a short cadence.
///
/// Deliberately its own task rather than a faster shared ticker:
/// the remount cadence still governs every other failure class,
/// so a dialect failure is not re-attempted every few seconds.
pub fn spawn_unreachable_poll_task(
    runtime: Arc<NetworkSharesRuntime>,
    cadence: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    let weak = Arc::downgrade(&runtime);
    drop(runtime);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(cadence);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(rt) = weak.upgrade() else { return };
            let _ = rt.unreachable_poll_pass().await;
        }
    })
}

/// Spawn a background task that runs
/// [`NetworkSharesHandle::refresh_discovery`] on every `cadence`
/// tick. Same lifecycle semantics as [`spawn_remount_task`].
pub fn spawn_discovery_task(
    runtime: Arc<NetworkSharesRuntime>,
    cadence: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    let weak = Arc::downgrade(&runtime);
    drop(runtime);
    tokio::spawn(async move {
        // Eager initial refresh: fire once immediately so the
        // operator UI populates within seconds of plugin load
        // rather than waiting one full cadence (5 min by
        // default). Then loop on the cadence for subsequent
        // sweeps.
        let mut ticker = tokio::time::interval(cadence);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume the tokio::time::interval immediate first-tick
        // so `ticker.tick().await` inside the loop below
        // returns after `cadence` elapses.
        ticker.tick().await;
        // Fire the eager initial refresh outside the loop.
        {
            let Some(rt) = weak.upgrade() else { return };
            if let Err(e) = rt.refresh_discovery().await {
                tracing::warn!(
                    plugin = crate::PLUGIN_NAME,
                    error = %e,
                    "initial discovery sweep failed; \
                     background task will retry on cadence"
                );
            }
        }
        loop {
            ticker.tick().await;
            let Some(rt) = weak.upgrade() else { return };
            if let Err(e) = rt.refresh_discovery().await {
                // Non-fatal, but MUST NOT be silent: an empty
                // discovered list looks identical to a
                // successfully-empty LAN, so a subprocess
                // usage error, dbus fault, or systemd unit
                // outage would look like "no NASes present"
                // without this trace.
                tracing::warn!(
                    plugin = crate::PLUGIN_NAME,
                    error = %e,
                    "background discovery sweep failed; \
                     prior discovered cache retained"
                );
            }
        }
    })
}

// --------------------------------------------------------------
// Operator verb dispatch (Ship 2g)
// --------------------------------------------------------------

/// Request payload for `network.share.add`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddShareRequest {
    /// Operator-set display name.
    pub alias: String,
    /// CIFS or NFS.
    pub fstype: FsType,
    /// Host IP or DNS name.
    pub host: String,
    /// Remote share path.
    pub path: String,
    /// Authentication shape.
    pub credentials: Credentials,
    /// Operator-supplied mount options string (may be empty).
    #[serde(default)]
    pub advanced_options: String,
    /// Secret typed on the same Add dialog. Stocked in the vault
    /// and never written onto the share record. Absent = the
    /// existing empty-vault path (boot remount stays Unmounted).
    #[serde(default, skip_serializing)]
    pub password: Option<String>,
}

/// Response payload for `network.share.add`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddShareResponse {
    /// The share_id minted for the new record.
    pub share_id: ShareId,
    /// Mount outcome — present when the initial mount attempt
    /// succeeded; carries the negotiated dialect + elapsed time.
    pub mount_report: Option<MountReport>,
    /// Human-readable mount-failure reason when the initial
    /// mount attempt failed. Absent on success.
    pub mount_error: Option<String>,
}

/// Request payload for `network.share.edit`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditShareRequest {
    /// The share to edit.
    pub share_id: ShareId,
    /// Optional new fields.
    pub edits: ShareEdits,
}

/// Response payload for `network.share.edit`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditShareResponse {
    /// Whether any field actually changed. `false` for a no-op
    /// edit — the widget renders a "nothing changed" hint.
    pub changed: bool,
}

/// Request payload for `network.share.remove`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveShareRequest {
    /// The share to remove.
    pub share_id: ShareId,
}

/// Response payload for `network.share.remove`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveShareResponse {
    /// The record that was removed (surfaced so the UI can
    /// render a snackbar / undo affordance without a second
    /// query).
    pub removed_record: ShareRecord,
}

/// Request payload for `network.share.mount`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountShareRequest {
    /// The share to mount.
    pub share_id: ShareId,
}

/// Response payload for `network.share.mount`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountShareResponse {
    /// The mount report — negotiated dialect + elapsed time.
    pub report: MountReport,
}

/// Request payload for `network.share.unmount`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnmountShareRequest {
    /// The share to unmount.
    pub share_id: ShareId,
    /// USB-parity Force. Absent / false is clean Disconnect.
    /// `true` lazy-detaches in PID 1's mount namespace.
    #[serde(default)]
    pub force: Option<bool>,
}

/// Response payload for `network.share.unmount`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnmountShareResponse {}

/// Response payload for `network.discovery.refresh`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshDiscoveryResponse {
    /// The refreshed NAS inventory.
    pub nas: Vec<DiscoveredNas>,
}

/// Errors surfaced by [`NetworkSharesRuntime::dispatch_verb`]
/// specific to verb routing (unknown request_type, undecodable
/// payload, unserialisable response). Execution failures nest
/// the existing [`MountError`] / [`SharesStateError`] shapes.
#[derive(Debug, thiserror::Error)]
pub enum VerbDispatchError {
    /// The `request_type` string did not match any known verb on
    /// this shelf.
    #[error("unknown request_type: {request_type}")]
    UnknownRequestType {
        /// The request_type the caller supplied.
        request_type: String,
    },
    /// The payload bytes did not decode into the expected
    /// request envelope for the verb.
    #[error("payload decode failed for {request_type}: {detail}")]
    PayloadDecode {
        /// The verb whose payload was undecodable.
        request_type: String,
        /// Serde error text.
        detail: String,
    },
    /// The verb executed but its underlying operation returned a
    /// persistence error.
    #[error("verb execution failed (persistence): {0}")]
    Persistence(#[from] SharesStateError),
    /// The verb executed but its underlying operation returned a
    /// mount error.
    #[error("verb execution failed (mount): {0}")]
    Mount(#[from] MountError),
    /// Response serialisation failed (should not happen with
    /// derived Serialize impls; surfaced defensively so a future
    /// custom Serialize does not silently corrupt the wire).
    #[error("response serialise failed for {request_type}: {detail}")]
    ResponseSerialise {
        /// The verb whose response failed to serialise.
        request_type: String,
        /// Serde error text.
        detail: String,
    },
}

/// The set of `request_type` strings this runtime dispatches.
/// Steward-side routing tables use this to know which shelf
/// requests to fan out to the runtime instance.
pub const NETWORK_SHARES_VERBS: &[&str] = &[
    "network.share.add",
    "network.share.edit",
    "network.share.remove",
    "network.share.mount",
    "network.share.unmount",
    "network.discovery.refresh",
    // Read verbs (read-then-subscribe seed for UI consumers).
    "network.share.list_configured",
    "network.discovery.list",
    "network.share.get_state",
    // The `network_share_events` subject is delta-only —
    // subscribers see events that fire after `subscribe`, not
    // the historical ring. The Sources Activity panel needs a
    // read-then-subscribe path so a freshly-loaded page shows
    // the last N mount/unmount/failed events without waiting
    // for a live transition; every other shares subject pairs
    // a subscribe with a matching read (list_configured,
    // get_state) and events should not be the exception.
    "network.share.list_events",
];

/// Response payload for `network.share.list_configured`.
#[derive(Debug, Clone, Serialize)]
pub struct ListConfiguredResponse {
    /// Snapshot of the configured-share envelope.
    pub envelope: ConfiguredSharesEnvelope,
}

/// Response payload for `network.discovery.list`.
#[derive(Debug, Clone, Serialize)]
pub struct ListDiscoveredResponse {
    /// Snapshot of the discovered-NAS envelope. Does NOT
    /// trigger a fresh sweep — use `network.discovery.refresh`
    /// for that.
    pub envelope: DiscoveredNasEnvelope,
}

/// Request payload for `network.share.get_state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetShareStateRequest {
    /// The share to read state for.
    pub share_id: ShareId,
}

/// Response payload for `network.share.get_state`. Envelope is
/// `None` when no share exists with the given id.
#[derive(Debug, Clone, Serialize)]
pub struct GetShareStateResponse {
    /// Snapshot of the per-share state envelope, or `None` when
    /// no share exists with the requested id.
    pub envelope: Option<ShareStateEnvelope>,
}

/// Response payload for `network.share.list_events`. Carries
/// the same [`ShareEventsEnvelope`] shape the subject seed
/// announce publishes on the `network_share_events` singleton
/// — read-then-subscribe consumers can decode the read verb's
/// response and the subject's `current_state` through one
/// decoder path.
#[derive(Debug, Clone, Serialize)]
pub struct ListEventsResponse {
    /// Snapshot of the bounded event ring at the moment the
    /// verb was dispatched. Empty at boot until the first
    /// lifecycle event lands; ordered oldest-first per the
    /// ring's insertion order.
    pub envelope: ShareEventsEnvelope,
}

/// Whether the runtime dispatches this request_type.
pub fn is_network_shares_verb(request_type: &str) -> bool {
    NETWORK_SHARES_VERBS.contains(&request_type)
}

impl NetworkSharesRuntime {
    /// Route an operator wire verb to the appropriate handle
    /// method. Steward wire-op plumbing calls this with the
    /// verb's `request_type` string + JSON payload bytes; the
    /// runtime parses, executes, and returns the response
    /// bytes. Unknown verbs / decode failures / serialise
    /// failures return [`VerbDispatchError`]; execution failures
    /// nest inside the same enum.
    pub async fn dispatch_verb(
        &self,
        request_type: &str,
        payload_bytes: &[u8],
    ) -> Result<Vec<u8>, VerbDispatchError> {
        match request_type {
            "network.share.add" => {
                let req: AddShareRequest =
                    decode_payload(request_type, payload_bytes)?;
                let supplied_password = req.password.clone();
                let record = ShareRecord::new(
                    req.alias,
                    req.fstype,
                    req.host,
                    req.path,
                    req.credentials,
                    req.advanced_options,
                    (self.now_fn)() as i64,
                );
                let credentials = record.credentials.clone();
                let share_id = self.add_share(record).await?;
                // Same dialog as Windows / Volumio: the operator
                // typed the secret with the Add. Stock it, then
                // mount. The prompt bus is not this path.
                if let Err(e) = self
                    .stock_supplied_password(
                        &credentials,
                        supplied_password.as_deref(),
                    )
                    .await
                {
                    return encode_response(
                        request_type,
                        &AddShareResponse {
                            share_id,
                            mount_report: None,
                            mount_error: Some(e),
                        },
                    );
                }
                let mount_res = self.mount_share(&share_id).await;
                let response = match mount_res {
                    Ok(report) => AddShareResponse {
                        share_id,
                        mount_report: Some(report),
                        mount_error: None,
                    },
                    Err(e) => AddShareResponse {
                        share_id,
                        mount_report: None,
                        mount_error: Some(format!("{e}")),
                    },
                };
                encode_response(request_type, &response)
            }
            "network.share.edit" => {
                let req: EditShareRequest =
                    decode_payload(request_type, payload_bytes)?;
                let changed = self.edit_share(&req.share_id, req.edits).await?;
                encode_response(request_type, &EditShareResponse { changed })
            }
            "network.share.remove" => {
                let req: RemoveShareRequest =
                    decode_payload(request_type, payload_bytes)?;
                // Remove is remove. The OS mount must be gone
                // before the row drops. Best-effort unmount then
                // delete is the field lie: Sources empty,
                // Activity "failed to disconnect", NFS still
                // mounted.
                //
                // MPD's hold is released inside `unmount_share`,
                // before the umount runs, for every caller —
                // Remove and disconnect alike. Releasing again
                // here would stop and prune an already-stopped,
                // already-pruned MPD and pay the update-settle
                // wait twice for one unmount.
                let mount_root = self
                    .get_share(&req.share_id)
                    .await?
                    .ok_or_else(|| MountError::ShareNotFound {
                        id: req.share_id.clone(),
                    })?
                    .mount_root;
                let unmount = self.unmount_share(&req.share_id).await;
                if (self.mount_point_check)(&mount_root) {
                    return Err(match unmount {
                        Err(e) => VerbDispatchError::Mount(e),
                        Ok(()) => {
                            VerbDispatchError::Mount(MountError::MountFailed {
                                id: req.share_id,
                                exit_code: None,
                                stderr: "umount reported success but \
                                         the path is still a mount"
                                    .to_string(),
                            })
                        }
                    });
                }
                let removed_record = self.remove_share(&req.share_id).await?;
                encode_response(
                    request_type,
                    &RemoveShareResponse { removed_record },
                )
            }
            "network.share.mount" => {
                let req: MountShareRequest =
                    decode_payload(request_type, payload_bytes)?;
                // mount_share runs the same credential check
                // internally, so a re-mount refuses for a
                // missing password symmetrically with
                // network.share.add.
                let report = self.mount_share(&req.share_id).await?;
                encode_response(request_type, &MountShareResponse { report })
            }
            "network.share.unmount" => {
                let req: UnmountShareRequest =
                    decode_payload(request_type, payload_bytes)?;
                self.unmount_share_ex(
                    &req.share_id,
                    req.force.unwrap_or(false),
                )
                .await?;
                // The operator asked for this share to be off,
                // by Disconnect or by Force. Remember it:
                // Unmounted with no failure class is exactly
                // what the remount cadence retries, so without
                // this the share is back within the tick and
                // the gesture reads as ignored.
                //
                // Stamped here rather than inside the unmount
                // itself because the edit cycle unmounts too,
                // and that is plumbing, not a gesture. Nothing
                // breaks if it is stamped there — the Mounting
                // transition that follows clears it either way
                // — so this placement is about the flag meaning
                // one thing: the operator asked.
                self.remember_operator_detach(&req.share_id).await;
                encode_response(request_type, &UnmountShareResponse {})
            }
            "network.discovery.refresh" => {
                let nas = self.refresh_discovery().await?;
                encode_response(request_type, &RefreshDiscoveryResponse { nas })
            }
            "network.share.list_configured" => {
                let envelope = self.compose_configured_envelope().await;
                encode_response(
                    request_type,
                    &ListConfiguredResponse { envelope },
                )
            }
            "network.discovery.list" => {
                let envelope = self.compose_discovered_envelope().await;
                encode_response(
                    request_type,
                    &ListDiscoveredResponse { envelope },
                )
            }
            "network.share.get_state" => {
                let req: GetShareStateRequest =
                    decode_payload(request_type, payload_bytes)?;
                let envelope =
                    self.compose_share_state_envelope(&req.share_id).await;
                encode_response(
                    request_type,
                    &GetShareStateResponse { envelope },
                )
            }
            "network.share.list_events" => {
                let envelope = self.compose_share_events_envelope();
                encode_response(request_type, &ListEventsResponse { envelope })
            }
            other => Err(VerbDispatchError::UnknownRequestType {
                request_type: other.to_string(),
            }),
        }
    }

    async fn compose_share_state_envelope(
        &self,
        share_id: &ShareId,
    ) -> Option<ShareStateEnvelope> {
        let g = self.share_states.lock().await;
        g.get(share_id).map(|e| e.to_envelope(share_id))
    }
}

fn decode_payload<T: for<'de> Deserialize<'de>>(
    request_type: &str,
    bytes: &[u8],
) -> Result<T, VerbDispatchError> {
    serde_json::from_slice(bytes).map_err(|e| {
        VerbDispatchError::PayloadDecode {
            request_type: request_type.to_string(),
            detail: e.to_string(),
        }
    })
}

fn encode_response<T: Serialize>(
    request_type: &str,
    response: &T,
) -> Result<Vec<u8>, VerbDispatchError> {
    serde_json::to_vec(response).map_err(|e| {
        VerbDispatchError::ResponseSerialise {
            request_type: request_type.to_string(),
            detail: e.to_string(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(alias: &str) -> ShareRecord {
        ShareRecord {
            share_id: ShareId::new_v4(),
            alias: alias.to_string(),
            fstype: FsType::Cifs,
            host: "192.0.2.10".to_string(),
            path: "Music".to_string(),
            credentials: Credentials::Guest,
            advanced_options: String::new(),
            persisted_vers: None,
            mount_root: ShareRecord::default_mount_root(alias),
            created_at_ms: 1_700_000_000_000,
            last_mounted_at_ms: None,
        }
    }

    #[test]
    fn empty_state_round_trips_through_toml() {
        let state = NetworkSharesState::empty();
        let text = toml::to_string_pretty(&state).expect("serialize");
        let parsed: NetworkSharesState =
            toml::from_str(&text).expect("deserialize");
        assert_eq!(state, parsed);
    }

    #[test]
    fn state_with_shares_round_trips_through_toml() {
        let mut state = NetworkSharesState::empty();
        state.insert(sample_record("Family NAS")).unwrap();
        let mut second = sample_record("Studio NAS");
        second.credentials = Credentials::UserPassword {
            username: "engineer".to_string(),
            credential_key: "studio-nas-password".to_string(),
            domain: None,
        };
        second.fstype = FsType::Nfs;
        state.insert(second).unwrap();

        let text = toml::to_string_pretty(&state).expect("serialize");
        let parsed: NetworkSharesState =
            toml::from_str(&text).expect("deserialize");
        assert_eq!(state, parsed);
    }

    #[test]
    fn load_missing_file_returns_empty() {
        let dir = tempdir();
        let path = dir.join("shares.toml");
        let state = NetworkSharesState::load(&path).expect("load");
        assert_eq!(state, NetworkSharesState::empty());
    }

    #[test]
    fn save_then_load_preserves_shape() {
        let dir = tempdir();
        let path = dir.join("shares.toml");
        let mut state = NetworkSharesState::empty();
        state.insert(sample_record("home")).unwrap();
        state.save(&path).expect("save");
        let reloaded = NetworkSharesState::load(&path).expect("load");
        assert_eq!(state, reloaded);
    }

    #[test]
    fn insert_duplicate_id_errors() {
        let mut state = NetworkSharesState::empty();
        let r = sample_record("first");
        let id = r.share_id.clone();
        state.insert(r).unwrap();
        let clashing = ShareRecord {
            share_id: id.clone(),
            ..sample_record("second")
        };
        let err = state.insert(clashing).unwrap_err();
        assert!(
            matches!(err, SharesStateError::DuplicateShareId { id: got } if got == id)
        );
    }

    #[test]
    fn remove_missing_id_errors() {
        let mut state = NetworkSharesState::empty();
        let missing = ShareId::new_v4();
        let err = state.remove(&missing).unwrap_err();
        assert!(
            matches!(err, SharesStateError::ShareNotFound { id: got } if got == missing)
        );
    }

    #[test]
    fn find_returns_inserted_record() {
        let mut state = NetworkSharesState::empty();
        let r = sample_record("primary");
        let id = r.share_id.clone();
        state.insert(r.clone()).unwrap();
        assert_eq!(state.find(&id), Some(&r));
    }

    #[test]
    fn find_mut_lets_caller_update_persisted_vers() {
        let mut state = NetworkSharesState::empty();
        let r = sample_record("primary");
        let id = r.share_id.clone();
        state.insert(r).unwrap();
        state.find_mut(&id).unwrap().persisted_vers = Some("3.0".to_string());
        assert_eq!(
            state.find(&id).and_then(|r| r.persisted_vers.as_deref()),
            Some("3.0")
        );
    }

    #[test]
    fn default_mount_root_sanitises_alias() {
        assert_eq!(
            ShareRecord::default_mount_root("Family NAS"),
            PathBuf::from("/var/lib/evo/music/NAS/Family_NAS")
        );
        assert_eq!(
            ShareRecord::default_mount_root("dev-rig/2024"),
            PathBuf::from("/var/lib/evo/music/NAS/dev-rig_2024")
        );
        assert_eq!(
            ShareRecord::default_mount_root(""),
            PathBuf::from("/var/lib/evo/music/NAS/share")
        );
    }

    #[test]
    fn atomic_save_leaves_no_tmp_file() {
        let dir = tempdir();
        let path = dir.join("shares.toml");
        let mut state = NetworkSharesState::empty();
        state.insert(sample_record("x")).unwrap();
        state.save(&path).unwrap();
        let tmp = path.with_extension("toml.tmp");
        assert!(!tmp.exists(), "temp file should be renamed atomically");
        assert!(path.exists(), "target file must exist after save");
    }

    #[test]
    fn schema_version_mismatch_errors_on_load() {
        let dir = tempdir();
        let path = dir.join("shares.toml");
        std::fs::write(
            &path,
            format!(
                "schema_version = {}\nshares = []\n",
                NETWORK_SHARES_SCHEMA_VERSION + 1
            ),
        )
        .unwrap();
        let err = NetworkSharesState::load(&path).unwrap_err();
        assert!(matches!(err, SharesStateError::UnsupportedSchema { .. }));
    }

    fn tempdir() -> std::path::PathBuf {
        let mut base = std::env::temp_dir();
        base.push(format!("evo-network-shares-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    // -----------------------------------------------------------
    // NetworkSharesRuntime (Ship 2b) CRUD tests
    // -----------------------------------------------------------

    fn built_record(alias: &str, host: &str) -> ShareRecord {
        let mut r = ShareRecord::new(
            alias.to_string(),
            FsType::Cifs,
            host.to_string(),
            "Music".to_string(),
            Credentials::Guest,
            String::new(),
            1_700_000_000_000,
        );
        // Production `ShareRecord::new` composes
        // `/var/lib/evo/music/NAS/<alias>` for the mount_root; in
        // tests the runtime's mkdir-before-mount step needs a
        // writable path. Redirect to a per-test tempdir.
        r.mount_root = tempdir().join(alias);
        r
    }

    #[tokio::test]
    async fn runtime_open_returns_empty_when_no_file() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).expect("open");
        assert!(rt.list_configured().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn runtime_add_returns_id_and_persists_across_reopen() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let record = built_record("Family NAS", "192.0.2.10");
        let expected_id = record.share_id.clone();
        let returned_id = rt.add_share(record).await.unwrap();
        assert_eq!(returned_id, expected_id);
        let rt2 = NetworkSharesRuntime::open(&dir).unwrap();
        let list = rt2.list_configured().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].share_id, expected_id);
    }

    #[tokio::test]
    async fn runtime_add_duplicate_id_errors_without_side_effect() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let record = built_record("First", "192.0.2.11");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        let clash = ShareRecord {
            share_id: id,
            ..built_record("Second", "192.0.2.12")
        };
        let err = rt.add_share(clash).await.unwrap_err();
        assert!(matches!(err, SharesStateError::DuplicateShareId { .. }));
        assert_eq!(rt.list_configured().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn runtime_edit_partial_updates_persist() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let record = built_record("Original", "192.0.2.20");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        let changed = rt
            .edit_share(
                &id,
                ShareEdits {
                    alias: Some("Renamed".to_string()),
                    host: Some("192.0.2.21".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(changed);
        let after = rt.get_share(&id).await.unwrap().unwrap();
        assert_eq!(after.alias, "Renamed");
        assert_eq!(after.host, "192.0.2.21");
        assert_eq!(after.path, "Music");
        let rt2 = NetworkSharesRuntime::open(&dir).unwrap();
        assert_eq!(rt2.list_configured().await.unwrap()[0].alias, "Renamed");
    }

    #[tokio::test]
    async fn runtime_edit_noop_returns_false() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let record = built_record("Same", "192.0.2.30");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        let changed = rt
            .edit_share(
                &id,
                ShareEdits {
                    alias: Some("Same".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!changed);
    }

    #[tokio::test]
    async fn runtime_edit_missing_id_errors() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let err = rt
            .edit_share(&ShareId::new_v4(), ShareEdits::default())
            .await
            .unwrap_err();
        assert!(matches!(err, SharesStateError::ShareNotFound { .. }));
    }

    #[tokio::test]
    async fn runtime_edit_fstype_clears_persisted_vers() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("SmbShare", "192.0.2.40");
        record.persisted_vers = Some("3.0".to_string());
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        rt.edit_share(
            &id,
            ShareEdits {
                fstype: Some(FsType::Nfs),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let after = rt.get_share(&id).await.unwrap().unwrap();
        assert_eq!(after.fstype, FsType::Nfs);
        assert!(after.persisted_vers.is_none());
    }

    #[tokio::test]
    async fn runtime_remove_returns_record_and_persists() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let record = built_record("GoAway", "192.0.2.50");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        let removed = rt.remove_share(&id).await.unwrap();
        assert_eq!(removed.share_id, id);
        assert_eq!(removed.alias, "GoAway");
        let rt2 = NetworkSharesRuntime::open(&dir).unwrap();
        assert!(rt2.list_configured().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn runtime_remove_deletes_empty_mount_root_directory() {
        // Regression: dead mount-root directories left behind
        // after remove_share appear as browsable garbage in the
        // operator's library. Fix: remove deletes the directory
        // when empty.
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mount_root = dir.join("music").join("NAS").join("ShareToRemove");
        std::fs::create_dir_all(&mount_root).unwrap();
        assert!(mount_root.is_dir(), "test setup: mount-root exists");
        let mut record = built_record("ShareToRemove", "192.0.2.60");
        record.mount_root = mount_root.clone();
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        rt.remove_share(&id).await.unwrap();
        assert!(
            !mount_root.exists(),
            "mount-root should have been deleted on remove"
        );
    }

    #[tokio::test]
    async fn runtime_remove_preserves_non_empty_mount_root_directory() {
        // Safety guard: never destroy operator files that sit
        // under the mount-root (e.g. the unmount did not drain,
        // or the operator placed content outside the framework's
        // flow). The operator sees a leftover directory in that
        // case — distinct from silent data loss.
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mount_root = dir.join("music").join("NAS").join("HasFiles");
        std::fs::create_dir_all(&mount_root).unwrap();
        // Simulate a file left behind (an unmount that failed to
        // drain the CIFS mount, or operator data outside the
        // framework's flow).
        std::fs::write(mount_root.join("residual.txt"), b"do not delete")
            .unwrap();
        let mut record = built_record("HasFiles", "192.0.2.61");
        record.mount_root = mount_root.clone();
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        rt.remove_share(&id).await.unwrap();
        assert!(
            mount_root.exists(),
            "mount-root should be preserved when non-empty; operator data \
             must not be silently destroyed"
        );
        assert!(
            mount_root.join("residual.txt").exists(),
            "residual file must survive remove"
        );
    }

    #[tokio::test]
    async fn runtime_remove_tolerates_missing_mount_root_directory() {
        // Idempotence: removing a share whose mount-root was
        // already gone (never mounted, previously cleaned, etc.)
        // does not error.
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mount_root = dir.join("music").join("NAS").join("NeverExisted");
        let mut record = built_record("NeverExisted", "192.0.2.62");
        record.mount_root = mount_root.clone();
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        // mount_root never created on disk; remove tolerates it.
        rt.remove_share(&id).await.unwrap();
    }

    #[tokio::test]
    async fn runtime_remove_missing_id_errors() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let err = rt.remove_share(&ShareId::new_v4()).await.unwrap_err();
        assert!(matches!(err, SharesStateError::ShareNotFound { .. }));
    }

    #[tokio::test]
    async fn runtime_get_share_returns_none_for_missing_id() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let got = rt.get_share(&ShareId::new_v4()).await.unwrap();
        assert!(got.is_none());
    }

    // -----------------------------------------------------------
    // Ship 2c: CIFS mount + probe ladder tests (mock executor)
    // -----------------------------------------------------------

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// One recorded subprocess invocation: `(program, args)`.
    type RecordedCall = (String, Vec<String>);

    /// Mock executor that returns caller-scripted outputs in
    /// sequence. Captures every invocation for inspection.
    struct ScriptedExecutor {
        outputs: Vec<CommandOutput>,
        calls: Arc<Mutex<Vec<RecordedCall>>>,
        cursor: AtomicUsize,
    }

    impl ScriptedExecutor {
        fn new(outputs: Vec<CommandOutput>) -> Arc<Self> {
            Arc::new(Self {
                outputs,
                calls: Arc::new(Mutex::new(Vec::new())),
                cursor: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl MountExecutor for ScriptedExecutor {
        async fn run(
            &self,
            program: &str,
            args: &[String],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, MountError> {
            let idx = self.cursor.fetch_add(1, Ordering::SeqCst);
            let mut calls = self.calls.lock().await;
            calls.push((program.to_string(), args.to_vec()));
            Ok(self
                .outputs
                .get(idx)
                .cloned()
                .expect("ScriptedExecutor: caller ran out of scripted outputs"))
        }
    }

    fn success_output() -> CommandOutput {
        CommandOutput {
            exit_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    fn failure_output(stderr: &str) -> CommandOutput {
        CommandOutput {
            exit_code: Some(32),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    fn build_runtime_with_executor(
        dir: &Path,
        executor: Arc<dyn MountExecutor>,
    ) -> NetworkSharesRuntime {
        NetworkSharesRuntime::builder(dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .build()
    }

    #[test]
    fn build_cifs_mount_args_guest_share() {
        let mut record = built_record("guest_share", "192.0.2.10");
        record.credentials = Credentials::Guest;
        let expected_mount_root =
            record.mount_root.to_string_lossy().into_owned();
        let args = build_cifs_mount_args(&record, "3.0", None);
        assert_eq!(args[0], "--collect");
        assert_eq!(args[1], "--type=cifs");
        assert!(args[2].starts_with("--options="));
        let options = &args[2];
        assert!(options.contains("vers=3.0"));
        assert!(options.contains("ro"));
        assert!(options.contains("iocharset=utf8"));
        assert!(options.contains("guest"));
        assert_eq!(args[3], "//192.0.2.10/Music");
        assert_eq!(args[4], expected_mount_root);
    }

    #[test]
    fn build_cifs_mount_args_userpassword_uses_credentials_file() {
        // UserPassword credentials never travel on argv. The
        // caller stages a credentials file elsewhere and passes
        // its path; `build_cifs_mount_args` emits
        // `credentials=<path>` and no other credential option.
        let mut record = built_record("auth_share", "192.0.2.11");
        record.credentials = Credentials::UserPassword {
            username: "engineer".to_string(),
            credential_key: "auth_share_pw".to_string(),
            domain: Some("EXAMPLE".to_string()),
        };
        let args = build_cifs_mount_args(
            &record,
            "3.1.1",
            Some(std::path::Path::new("/tmp/creds")),
        );
        let options = &args[2];
        assert!(options.contains("credentials=/tmp/creds"));
        assert!(!options.contains("username="));
        assert!(!options.contains("password="));
        assert!(!options.contains("domain="));
        assert!(!options.contains("guest"));
    }

    #[test]
    fn build_cifs_mount_args_userpassword_with_no_creds_file_omits_credentials()
    {
        // Regression: when the caller failed to stage the
        // credentials file, no credential option is emitted at
        // all. mount.cifs falls back to anonymous and the
        // auth-refusal parser surfaces the honest error.
        let mut record = built_record("auth_share", "192.0.2.11");
        record.credentials = Credentials::UserPassword {
            username: "engineer".to_string(),
            credential_key: "auth_share_pw".to_string(),
            domain: None,
        };
        let args = build_cifs_mount_args(&record, "3.1.1", None);
        let options = &args[2];
        assert!(!options.contains("credentials="));
        assert!(!options.contains("username="));
        assert!(!options.contains("password="));
    }

    #[test]
    fn compose_cifs_credentials_file_carries_all_three_fields() {
        let body = compose_cifs_credentials_file(
            "engineer",
            "hunter2",
            Some("EXAMPLE"),
        );
        assert!(body.contains("username=engineer\n"));
        assert!(body.contains("password=hunter2\n"));
        assert!(body.contains("domain=EXAMPLE\n"));
    }

    #[test]
    fn compose_cifs_credentials_file_omits_domain_when_absent() {
        let body = compose_cifs_credentials_file("engineer", "hunter2", None);
        assert!(body.contains("username=engineer\n"));
        assert!(body.contains("password=hunter2\n"));
        assert!(!body.contains("domain="));
    }

    #[test]
    fn is_cifs_auth_refusal_recognises_common_signatures() {
        assert!(is_cifs_auth_refusal(Some(13), ""));
        assert!(is_cifs_auth_refusal(
            Some(32),
            "mount error(13): NT_STATUS_LOGON_FAILURE"
        ));
        assert!(is_cifs_auth_refusal(Some(32), "Permission denied"));
        assert!(is_cifs_auth_refusal(
            Some(32),
            "mount error(13): NT_STATUS_ACCESS_DENIED"
        ));
        assert!(is_cifs_auth_refusal(
            Some(1),
            "Status: STATUS_ACCOUNT_LOCKED_OUT"
        ));
        // systemd-mount exit 32 + errno in stderr body only
        assert!(is_cifs_auth_refusal(
            Some(32),
            "Job failed.\nmount error(13): Permission denied"
        ));
    }

    #[test]
    fn is_nfs_auth_refusal_recognises_server_refusals() {
        for stderr in [
            "mount.nfs: access denied by server while mounting 192.0.2.1:/vol",
            "mount.nfs: Permission denied",
            "mount.nfs: RPC: Authentication error; why = Client credential too weak",
            "mount.nfs: no permission to mount",
        ] {
            assert!(
                is_nfs_auth_refusal(stderr),
                "should be a refusal: {stderr}"
            );
        }
    }

    #[test]
    fn is_nfs_auth_refusal_rejects_reachability_failures() {
        // The whole point of the remount pass. If any of these
        // classify as a refusal, a NAS that was rebooting never
        // comes back without the operator.
        for stderr in [
            "mount.nfs: Connection refused",
            "mount.nfs: No route to host",
            "mount.nfs: Connection timed out",
            "mount.nfs: Network is unreachable",
            "mount.nfs: Stale file handle",
        ] {
            assert!(
                !is_nfs_auth_refusal(stderr),
                "should NOT be a refusal: {stderr}"
            );
        }
    }

    #[test]
    fn is_cifs_auth_refusal_rejects_dialect_errors() {
        assert!(!is_cifs_auth_refusal(
            Some(32),
            "cifs: bad option 'vers=1.0'"
        ));
        assert!(!is_cifs_auth_refusal(Some(2), "No such device"));
        // Opaque systemd-mount text alone is NOT auth refusal —
        // classification needs journal fragments or exit 13.
        assert!(!is_cifs_auth_refusal(
            Some(32),
            "Job failed. See \"journalctl -xe\" for details."
        ));
    }

    #[test]
    fn is_path_mounted_in_proc_mounts_matches_target_column() {
        let proc = "\
//192.0.2.1/share /var/lib/evo/music/NAS/Audio cifs ro,vers=2.0 0 0\n\
tmpfs /tmp tmpfs rw 0 0\n";
        assert!(is_path_mounted_in_proc_mounts(
            proc,
            Path::new("/var/lib/evo/music/NAS/Audio")
        ));
        assert!(!is_path_mounted_in_proc_mounts(
            proc,
            Path::new("/var/lib/evo/music/NAS/Other")
        ));
    }

    #[test]
    fn parse_cifs_version_from_proc_mounts_reads_vers() {
        let proc = "//h/p /var/lib/evo/music/NAS/Audio cifs ro,vers=2.0,cache=strict 0 0\n";
        assert_eq!(
            parse_cifs_version_from_proc_mounts(
                proc,
                Path::new("/var/lib/evo/music/NAS/Audio")
            )
            .as_deref(),
            Some("2.0")
        );
        assert_eq!(
            parse_cifs_version_from_proc_mounts(
                proc,
                Path::new("/var/lib/evo/music/NAS/Missing")
            ),
            None
        );
    }

    #[tokio::test]
    async fn add_refuses_a_blank_host_and_writes_nothing() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        for blank in ["", "   "] {
            let mut record = built_record("target", blank);
            record.alias = "Family NAS".to_string();
            let err = rt.add_share(record).await.unwrap_err();
            assert!(matches!(err, SharesStateError::BlankHost));
            assert!(
                rt.list_configured().await.unwrap().is_empty(),
                "a refused add must leave the store empty",
            );
        }
    }

    #[tokio::test]
    async fn add_refuses_a_blank_path_and_writes_nothing() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        for blank in ["", "   "] {
            let mut record = built_record("target", "192.0.2.44");
            record.alias = "Family NAS".to_string();
            record.path = blank.to_string();
            let err = rt.add_share(record).await.unwrap_err();
            assert!(matches!(err, SharesStateError::BlankPath));
            assert!(rt.list_configured().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn add_still_accepts_a_real_host_and_path() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "Family NAS".to_string();
        record.path = "multimedia/audio".to_string();

        rt.add_share(record).await.unwrap();
        let configured = rt.list_configured().await.unwrap();
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].host, "192.0.2.44");
        assert_eq!(configured[0].path, "multimedia/audio");
    }

    #[tokio::test]
    async fn edit_refuses_a_blank_retarget_and_keeps_the_old_values() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "Family NAS".to_string();
        record.path = "multimedia/audio".to_string();
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        for blank in ["", "   "] {
            let err = rt
                .edit_share(
                    &id,
                    ShareEdits {
                        host: Some(blank.to_string()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SharesStateError::BlankHost));

            let err = rt
                .edit_share(
                    &id,
                    ShareEdits {
                        path: Some(blank.to_string()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SharesStateError::BlankPath));

            let configured = rt.list_configured().await.unwrap();
            assert_eq!(
                configured[0].host, "192.0.2.44",
                "a refused retarget must leave the record alone",
            );
            assert_eq!(configured[0].path, "multimedia/audio");
        }
    }

    #[tokio::test]
    async fn edit_without_a_host_or_path_is_still_a_no_op_on_them() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "Family NAS".to_string();
        record.path = "multimedia/audio".to_string();
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        rt.edit_share(
            &id,
            ShareEdits {
                alias: Some("Attic NAS".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let configured = rt.list_configured().await.unwrap();
        assert_eq!(configured[0].alias, "Attic NAS");
        assert_eq!(configured[0].host, "192.0.2.44");
        assert_eq!(configured[0].path, "multimedia/audio");
    }

    #[tokio::test]
    async fn add_refuses_an_empty_alias_and_writes_nothing() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = String::new();

        let err = rt.add_share(record).await.unwrap_err();
        assert!(matches!(err, SharesStateError::BlankAlias));
        assert!(
            rt.list_configured().await.unwrap().is_empty(),
            "a refused add must leave the store empty",
        );
    }

    #[tokio::test]
    async fn add_refuses_a_whitespace_only_alias_and_writes_nothing() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "   ".to_string();

        let err = rt.add_share(record).await.unwrap_err();
        assert!(matches!(err, SharesStateError::BlankAlias));
        assert!(rt.list_configured().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_still_accepts_a_real_alias() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "Family NAS".to_string();

        rt.add_share(record).await.unwrap();
        let configured = rt.list_configured().await.unwrap();
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].alias, "Family NAS");
    }

    #[tokio::test]
    async fn edit_refuses_a_blank_rename_and_keeps_the_old_alias() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "Family NAS".to_string();
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        for blank in ["", "   "] {
            let err = rt
                .edit_share(
                    &id,
                    ShareEdits {
                        alias: Some(blank.to_string()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SharesStateError::BlankAlias));
            let configured = rt.list_configured().await.unwrap();
            assert_eq!(
                configured[0].alias, "Family NAS",
                "a refused rename must leave the record alone",
            );
        }
    }

    #[tokio::test]
    async fn edit_without_an_alias_is_still_a_no_op_on_the_name() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "Family NAS".to_string();
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        rt.edit_share(
            &id,
            ShareEdits {
                host: Some("192.0.2.55".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let configured = rt.list_configured().await.unwrap();
        assert_eq!(configured[0].alias, "Family NAS");
        assert_eq!(configured[0].host, "192.0.2.55");
    }

    #[tokio::test]
    async fn a_mounted_event_carries_the_alias_the_operator_typed() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "Family NAS".to_string();
        let id = record.share_id.clone();
        rt.add_share(record.clone()).await.unwrap();

        rt.publish_share_event(ShareEvent::mounted(
            &record,
            Some("3.1.1".to_string()),
            1_700_000_000_000,
        ))
        .await;

        let env = rt.compose_share_events_envelope();
        let ev = env.events.last().expect("one event");
        assert_eq!(ev.alias, "Family NAS");
        assert_eq!(ev.share_id, id.0);
        assert_eq!(ev.kind, "mounted");
        // Serialised shape carries it too — the glass reads JSON.
        let json = envelope_to_json(&env);
        assert_eq!(json["events"][0]["alias"], "Family NAS");
    }

    #[tokio::test]
    async fn a_mount_failed_event_keeps_its_detail_and_still_names_the_share() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "Studio".to_string();
        rt.add_share(record.clone()).await.unwrap();

        rt.publish_share_event(ShareEvent::mount_failed(
            &record,
            "mount error(13): Permission denied".to_string(),
            1_700_000_000_000,
        ))
        .await;

        let env = rt.compose_share_events_envelope();
        let ev = env.events.last().expect("one event");
        assert_eq!(ev.alias, "Studio");
        // detail stays the failure reason, untouched by the alias.
        assert_eq!(
            ev.detail.as_deref(),
            Some("mount error(13): Permission denied")
        );
    }

    #[tokio::test]
    async fn the_ring_keeps_the_alias_after_the_record_is_removed() {
        // The reason the alias rides on the event: once the
        // share is gone there is nothing left to look up, and
        // the line describing its last mount must still name it.
        let dir = tempdir();
        let rt = NetworkSharesRuntime::open(&dir).unwrap();
        let mut record = built_record("target", "192.0.2.44");
        record.alias = "Attic Drive".to_string();
        let id = record.share_id.clone();
        rt.add_share(record.clone()).await.unwrap();

        rt.publish_share_event(ShareEvent::unmounted(
            &record,
            1_700_000_000_000,
        ))
        .await;
        rt.remove_share(&id).await.unwrap();

        assert!(
            rt.list_configured().await.unwrap().is_empty(),
            "record must be gone for this test to mean anything",
        );
        let env = rt.compose_share_events_envelope();
        let ev = env.events.last().expect("event survives the record");
        assert_eq!(ev.alias, "Attic Drive");
        assert_eq!(ev.share_id, id.0);
    }

    #[test]
    fn is_mount_directory_missing_matches_common_enoent_renderings() {
        let root = Path::new("/var/lib/evo/music/NAS/foo");
        assert!(is_mount_directory_missing(
            "Couldn't chdir to /var/lib/evo/music/NAS/foo: No such file or directory",
            root
        ));
        assert!(is_mount_directory_missing(
            "mount: /var/lib/evo/music/NAS/foo: No such file or directory",
            root
        ));
        assert!(!is_mount_directory_missing("Permission denied", root));
        assert!(!is_mount_directory_missing("cifs: bad option", root));
    }

    #[test]
    fn is_mount_directory_missing_ignores_the_systemd_transient_unit_file() {
        // systemd-mount's own bookkeeping ENOENT
        // is about a unit file under /run/systemd/transient, not
        // about the share's mount point. Reading it as a missing
        // music directory is what kept the bad password alive.
        let root = Path::new("/var/lib/evo/music/NAS/audio");
        let transient = "Failed to open /run/systemd/transient/\
var-lib-evo-music-NAS-audio.mount: No such file or directory";
        assert!(!is_mount_directory_missing(transient, root));
    }

    #[test]
    fn classify_cifs_auth_wins_over_a_transient_unit_enoent() {
        // The field case: the unit journal carries systemd's
        // transient ENOENT, the helper carries mount error(13).
        // Both are present; the refusal is the one that matters.
        let root = Path::new("/var/lib/evo/music/NAS/audio");
        let unit = "Failed to open /run/systemd/transient/\
var-lib-evo-music-NAS-audio.mount: No such file or directory";
        let helper = "mount error(13): Permission denied";
        let (kind, combined) = classify_mount_failure(
            Some(32),
            helper,
            unit,
            root,
            is_cifs_auth_refusal,
        );
        assert_eq!(kind, MountFailureKind::AuthRefused);
        // Neither source is discarded - the operator sees both.
        assert!(combined.contains("mount error(13)"));
        assert!(combined.contains("/run/systemd/transient/"));
    }

    #[test]
    fn classify_cifs_chdir_enoent_is_still_directory_missing() {
        let root = Path::new("/var/lib/evo/music/NAS/target");
        let (kind, _) = classify_mount_failure(
            Some(32),
            "Couldn't chdir to /var/lib/evo/music/NAS/target: \
No such file or directory",
            "",
            root,
            is_cifs_auth_refusal,
        );
        assert_eq!(kind, MountFailureKind::DirectoryMissing);
    }

    #[test]
    fn classify_cifs_clean_logon_failure_is_auth_refused() {
        let root = Path::new("/var/lib/evo/music/NAS/audio");
        let (kind, _) = classify_mount_failure(
            Some(32),
            "mount error: NT_STATUS_LOGON_FAILURE",
            "",
            root,
            is_cifs_auth_refusal,
        );
        assert_eq!(kind, MountFailureKind::AuthRefused);
    }

    #[test]
    fn classify_nfs_keeps_auth_ahead_of_directory_missing() {
        // NFS already asked the auth question first. The shared
        // combiner must not invert that.
        let root = Path::new("/var/lib/evo/music/NAS/export");
        let (kind, _) = classify_mount_failure(
            Some(32),
            "mount.nfs: access denied by server while mounting",
            "Failed to open /run/systemd/transient/x.mount: \
No such file or directory",
            root,
            |_exit, stderr| is_nfs_auth_refusal(stderr),
        );
        assert_eq!(kind, MountFailureKind::AuthRefused);
    }

    #[test]
    fn classify_unrecognised_failure_stays_other() {
        let root = Path::new("/var/lib/evo/music/NAS/audio");
        let (kind, _) = classify_mount_failure(
            Some(32),
            "mount error(112): Host is down",
            "",
            root,
            is_cifs_auth_refusal,
        );
        assert_eq!(kind, MountFailureKind::Other);
    }

    #[test]
    fn refused_password_is_permanent_and_missing_directory_is_transient() {
        assert_eq!(
            MountError::AuthenticationRefused {
                id: ShareId::new_v4(),
                exit_code: Some(32),
                stderr: String::new(),
            }
            .failure_class(),
            FailureClass::Permanent
        );
        assert_eq!(
            MountError::MountDirectoryMissing {
                id: ShareId::new_v4(),
                mount_root: PathBuf::from("/var/lib/evo/music/NAS/x"),
                reason: String::new(),
            }
            .failure_class(),
            FailureClass::Transient
        );
    }

    #[tokio::test]
    async fn mount_cifs_directory_missing_short_circuits_ladder() {
        // First mount attempt returns ENOENT. The dialect probe
        // must short-circuit — otherwise we'd walk the full
        // ladder and mislabel five ENOENTs as
        // DialectProbeExhausted, exactly the failure the UI
        // team's memo #5 identified on the live rig.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "Couldn't chdir to /var/lib/evo/music/NAS/target: No such file or directory",
        )]);
        let rt = build_runtime_with_executor(&dir, executor.clone());
        let record = built_record("target", "192.0.2.44");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        match &err {
            MountError::MountDirectoryMissing { .. } => {}
            other => panic!("expected MountDirectoryMissing; got {other:?}"),
        }
        let calls = executor.calls.lock().await;
        assert_eq!(
            calls.len(),
            1,
            "ENOENT short-circuit must fire before the second dialect",
        );
    }

    #[tokio::test]
    async fn mount_cifs_userpassword_auth_refused_deletes_vault_entry() {
        // AuthenticationRefused triggers the runtime to clear
        // the vault entry rather than re-offer a secret the
        // server has already rejected. The next mount refuses
        // for a missing credential until Edit stocks the new
        // one.
        // NETWORK-SOURCES-DESIGN.md §5.6.5 (password refresh on
        // NAS-side rotation).
        let dir = tempdir();
        let creds_root = dir.join("credentials");
        std::fs::create_dir_all(&creds_root).unwrap();
        let store = Arc::new(FileCredentialStore::new(creds_root.clone()));
        store.store_password("rotate_key", b"stale").await.unwrap();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "mount error(13): NT_STATUS_LOGON_FAILURE",
        )]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_credential_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>
            )
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .build();
        let mut record = built_record("rotator", "192.0.2.77");
        record.credentials = Credentials::UserPassword {
            username: "engineer".to_string(),
            credential_key: "rotate_key".to_string(),
            domain: Some("EXAMPLE".to_string()),
        };
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        assert!(matches!(err, MountError::AuthenticationRefused { .. }));

        // Vault entry MUST be gone: the rejected secret is not
        // offered again.
        assert!(
            store.fetch_password("rotate_key").await.is_none(),
            "auth-refusal must clear the stale vault entry",
        );
    }

    #[tokio::test]
    async fn transient_unit_enoent_beside_mount_error_13_clears_the_vault() {
        // The field case, reproduced. A failed attempt carries
        // systemd's transient-unit ENOENT
        // AND mount error(13). Before the combiner, the ENOENT
        // was read first, the attempt was filed Transient as
        // MountDirectoryMissing, the vault entry survived, and
        // the five-minute remount pass kept re-sending the
        // rejected password with no prompt ever raised.
        let dir = tempdir();
        let creds_root = dir.join("credentials");
        std::fs::create_dir_all(&creds_root).unwrap();
        let store = Arc::new(FileCredentialStore::new(creds_root.clone()));
        store.store_password("live_key", b"wrong").await.unwrap();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "Failed to open /run/systemd/transient/\
var-lib-evo-music-NAS-audio.mount: No such file or directory\n\
mount error(13): Permission denied",
        )]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_credential_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>
            )
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .build();
        let mut record = built_record("audio", "192.0.2.1");
        record.credentials = Credentials::UserPassword {
            username: "operator".to_string(),
            credential_key: "live_key".to_string(),
            domain: None,
        };
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        assert!(
            matches!(err, MountError::AuthenticationRefused { .. }),
            "transient-unit ENOENT must not hide mount error(13); got {err:?}",
        );
        assert_eq!(err.failure_class(), FailureClass::Permanent);
        assert!(
            store.fetch_password("live_key").await.is_none(),
            "the refused secret must leave the vault so the next \
             mount can prompt",
        );
    }

    #[test]
    fn systemd_mount_unit_name_matches_systemd_escape() {
        // Canonical case: /var/lib/evo/music/NAS/alias
        // → var-lib-evo-music-NAS-alias.mount
        assert_eq!(
            systemd_mount_unit_name(std::path::Path::new(
                "/var/lib/evo/music/NAS/Music"
            )),
            "var-lib-evo-music-NAS-Music.mount"
        );
        // Dash in the alias must be escaped to \x2d — this is
        // the exact case the ls-from-host reference demo
        // produced (`consumer-check` in the alias).
        assert_eq!(
            systemd_mount_unit_name(std::path::Path::new(
                "/var/lib/evo/music/NAS/consumer-check"
            )),
            "var-lib-evo-music-NAS-consumer\\x2dcheck.mount"
        );
        // Root becomes -.mount per systemd convention.
        assert_eq!(
            systemd_mount_unit_name(std::path::Path::new("/")),
            "-.mount"
        );
    }

    #[test]
    fn filter_self_out_removes_loopback_ips() {
        let hits = vec![
            ("SELF".to_string(), "127.0.0.1".to_string()),
            ("NAS".to_string(), "192.0.2.100".to_string()),
        ];
        let filtered = filter_self_out(hits);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].1, "192.0.2.100");
    }

    #[test]
    fn filter_self_out_removes_ipv6_loopback() {
        let hits = vec![
            ("SELF".to_string(), "::1".to_string()),
            ("NAS".to_string(), "192.0.2.100".to_string()),
        ];
        let filtered = filter_self_out(hits);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].1, "192.0.2.100");
    }

    #[tokio::test]
    async fn mount_nfs_directory_missing_maps_to_directory_missing_variant() {
        let dir = tempdir();
        let mut record = built_record("nfs", "192.0.2.100");
        record.fstype = FsType::Nfs;
        // mount.nfs names the mount point it actually tried, so
        // the fixture has to name this record's own mount_root.
        // The previous fixture quoted the production path while
        // the record pointed at a tempdir - a rendering the
        // helper could never emit for this share.
        let executor = ScriptedExecutor::new(vec![failure_output(&format!(
            "mount: {}: No such file or directory",
            record.mount_root.display()
        ))]);
        let rt = build_runtime_with_executor(&dir, executor);
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        assert!(matches!(err, MountError::MountDirectoryMissing { .. }));
    }

    #[test]
    fn build_cifs_mount_args_keyfile() {
        let mut record = built_record("key_share", "192.0.2.12");
        record.credentials = Credentials::KeyFile {
            path: PathBuf::from("/etc/evo/cifs.creds"),
        };
        let args = build_cifs_mount_args(&record, "2.1", None);
        assert!(args[2].contains("credentials=/etc/evo/cifs.creds"));
    }

    #[test]
    fn build_cifs_mount_args_appends_operator_options() {
        let mut record = built_record("with_opts", "192.0.2.13");
        record.advanced_options = "rw,uid=1000".to_string();
        let args = build_cifs_mount_args(&record, "3.0", None);
        assert!(args[2].contains("rw,uid=1000"));
    }

    #[tokio::test]
    async fn mount_cifs_persisted_vers_fast_path_single_call() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![success_output()]);
        let rt = build_runtime_with_executor(&dir, executor.clone());
        let mut record = built_record("known_good", "192.0.2.20");
        record.persisted_vers = Some("3.0".to_string());
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let report = rt.mount_share(&id).await.unwrap();
        assert_eq!(report.share_id, id);
        assert_eq!(report.negotiated_version.as_deref(), Some("3.0"));

        let calls = executor.calls.lock().await;
        assert_eq!(calls.len(), 1, "fast-path must make exactly one call");
        assert!(calls[0].1.iter().any(|a| a.contains("vers=3.0")));
    }

    #[tokio::test]
    async fn mount_cifs_probe_ladder_iterates_and_persists_first_success() {
        let dir = tempdir();
        // Ascending ladder (volumio-evo shape): fail on 2.0, 2.1, 3.0; succeed on 3.02.
        let executor = ScriptedExecutor::new(vec![
            failure_output("mount error(112): Host is down"),
            failure_output("mount error(112): Host is down"),
            failure_output("mount error(112): Host is down"),
            success_output(),
        ]);
        let rt = build_runtime_with_executor(&dir, executor.clone());
        let record = built_record("no_persisted", "192.0.2.21");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let report = rt.mount_share(&id).await.unwrap();
        assert_eq!(report.negotiated_version.as_deref(), Some("3.02"));

        let calls = executor.calls.lock().await;
        assert_eq!(calls.len(), 4, "probe iterates until success");
        assert!(calls[0].1.iter().any(|a| a.contains("vers=2.0")));
        assert!(calls[3].1.iter().any(|a| a.contains("vers=3.02")));

        let after = rt.get_share(&id).await.unwrap().unwrap();
        assert_eq!(after.persisted_vers.as_deref(), Some("3.02"));
        assert_eq!(after.last_mounted_at_ms, Some(1_700_000_100_000_i64));
    }

    #[tokio::test]
    async fn mount_cifs_fast_path_failure_falls_back_to_full_ladder() {
        let dir = tempdir();
        // fast-path 3.0 fails; then full ascending ladder tries
        // 2.0 (fail), 2.1 (success). Persisted 3.0 is skipped
        // on the ladder-side iteration.
        let executor = ScriptedExecutor::new(vec![
            failure_output("stale dialect"), // fast-path 3.0
            failure_output("still bad"),     // ladder 2.0
            success_output(),                // ladder 2.1
        ]);
        let rt = build_runtime_with_executor(&dir, executor.clone());
        let mut record = built_record("stale", "192.0.2.22");
        record.persisted_vers = Some("3.0".to_string());
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let report = rt.mount_share(&id).await.unwrap();
        assert_eq!(report.negotiated_version.as_deref(), Some("2.1"));

        let calls = executor.calls.lock().await;
        assert_eq!(calls.len(), 3);
        assert!(calls[0].1.iter().any(|a| a.contains("vers=3.0")));
        assert!(calls[1].1.iter().any(|a| a.contains("vers=2.0")));
        assert!(calls[2].1.iter().any(|a| a.contains("vers=2.1")));
        // The 3.0 attempt is not re-tried on the ladder-side sweep.
        // Match on `vers=3.0,` to avoid a false positive against
        // `vers=3.02,` in the same option string.
        assert!(
            !calls[1..]
                .iter()
                .any(|(_, a)| a.iter().any(|s| s.contains("vers=3.0,"))),
            "ladder pass must skip the fast-path dialect"
        );

        let after = rt.get_share(&id).await.unwrap().unwrap();
        assert_eq!(after.persisted_vers.as_deref(), Some("2.1"));
    }

    /// Build a runtime whose share host never answers.
    fn build_runtime_host_down(
        dir: &Path,
        executor: Arc<dyn MountExecutor>,
    ) -> NetworkSharesRuntime {
        NetworkSharesRuntime::builder(dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_host_reachable(Arc::new(|_: &str, _: u16| false))
            .build()
    }

    #[test]
    fn probe_port_is_total_over_filesystem_type() {
        assert_eq!(probe_port_for_fstype(FsType::Cifs), 445);
        assert_eq!(probe_port_for_fstype(FsType::Nfs), 2049);
    }

    #[tokio::test]
    async fn a_failed_unmount_over_a_live_mount_stays_mounted() {
        // umount refuses a busy target routinely and leaves the
        // mount exactly as it was. Reporting Failed there puts the
        // tile in a failed state over a share the operator is
        // listening to, and hands the retry pass a live mount to
        // re-attempt.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "umount: /mnt/x: target is busy",
        )]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            // The OS still has the path: this is the authority the
            // state must follow.
            .with_mount_point_check(Arc::new(|_: &Path| true))
            .build();
        let record = built_record("busy_share", "192.0.2.28");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.unmount_share(&id).await.unwrap_err();
        assert!(
            matches!(err, MountError::Busy { .. }),
            "a busy target is told apart from a broken one: {err:?}"
        );
        let g = rt.share_states.lock().await;
        let entry = g.get(&id).expect("share state recorded");
        assert_eq!(
            entry.state,
            MountState::Mounted,
            "a live OS mount must not be reported Failed because umount refused"
        );
        assert_eq!(
            entry.failure_class, None,
            "a share that is still mounted carries no failure class"
        );
    }

    /// The exact stderr `systemd-umount` returned on .24 for a share a
    /// reader still held (event `unmount_failed`, 2026-11-21). The
    /// kernel said EBUSY; systemd rendered it as an opaque job failure.
    const FIELD_JOB_FAILED: &str =
        "Job failed. See \"journalctl -xe\" for details.\n";

    #[tokio::test]
    async fn an_opaque_job_failure_over_a_live_mount_is_busy() {
        let dir = tempdir();
        let executor =
            ScriptedExecutor::new(vec![failure_output(FIELD_JOB_FAILED)]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_200_000))
            .with_mount_point_check(Arc::new(|_: &Path| true))
            .build();
        let record = built_record("job_failed_live", "192.0.2.81");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        let err = rt.unmount_share(&id).await.unwrap_err();
        assert!(
            matches!(err, MountError::Busy { .. }),
            "systemd's opaque EBUSY over a mount that is still there \
             is a busy share: {err:?}"
        );
    }

    #[tokio::test]
    async fn an_opaque_job_failure_with_the_mount_gone_is_not_busy() {
        let dir = tempdir();
        let executor =
            ScriptedExecutor::new(vec![failure_output(FIELD_JOB_FAILED)]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_300_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .build();
        let record = built_record("job_failed_gone", "192.0.2.82");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        let err = rt.unmount_share(&id).await.unwrap_err();
        assert!(
            matches!(err, MountError::MountFailed { .. }),
            "nothing is holding a mount that is not there: {err:?}"
        );
    }

    #[test]
    fn is_opaque_job_failure_matches_only_the_systemd_wording() {
        assert!(is_opaque_job_failure(FIELD_JOB_FAILED));
        assert!(is_opaque_job_failure("Job failed."));
        assert!(!is_opaque_job_failure("umount: /mnt: not mounted"));
        assert!(!is_opaque_job_failure(""));
    }

    /// End to end over the argv, not just the decision helper:
    /// a CIFS disconnect under production's wiring must not send
    /// `-l` to `systemd-umount`, where it means `--full` and
    /// never detached anything.
    #[tokio::test]
    async fn cifs_unmount_sends_no_lazy_flag_to_systemd_umount() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![CommandOutput {
            exit_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            // Non-root service identity: `sudo -n
            // /usr/bin/systemd-umount <root>`.
            .with_sudo_wrapping(true)
            .build();
        let record = built_record("cifs_share", "192.0.2.29");
        let id = record.share_id.clone();
        let mount_root = record.mount_root.clone();
        rt.add_share(record).await.unwrap();

        rt.unmount_share(&id).await.unwrap();

        let calls = executor.calls.lock().await;
        let (program, args) = calls.last().expect("umount ran");
        assert_eq!(program, "sudo");
        assert_eq!(
            args,
            &vec![
                "-n".to_string(),
                "/usr/bin/systemd-umount".to_string(),
                mount_root.to_string_lossy().into_owned(),
            ],
            "no -l: systemd-umount reads it as --full"
        );
    }

    #[tokio::test]
    async fn force_unmount_asks_pid_one_and_never_systemd_umount() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![CommandOutput {
            exit_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_sudo_wrapping(true)
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .build();
        let record = built_record("force_share", "192.0.2.33");
        let id = record.share_id.clone();
        let mount_root = record.mount_root.clone();
        rt.add_share(record).await.unwrap();

        rt.unmount_share_ex(&id, true).await.unwrap();

        let calls = executor.calls.lock().await;
        let (program, args) = calls.last().expect("force ran");
        assert_eq!(program, "sudo");
        assert_eq!(
            args,
            &vec![
                "-n".to_string(),
                "/usr/bin/systemd-run".to_string(),
                "--quiet".to_string(),
                "--wait".to_string(),
                "--collect".to_string(),
                "--pipe".to_string(),
                "--working-directory=/".to_string(),
                "--".to_string(),
                "/bin/umount".to_string(),
                "-i".to_string(),
                "-l".to_string(),
                mount_root.to_string_lossy().into_owned(),
            ]
        );
        assert!(!args.iter().any(|s| s.contains("systemd-umount")));
        let g = rt.share_states.lock().await;
        assert_eq!(g.get(&id).expect("state").state, MountState::Unmounted);
    }

    /// The other direction. Where `-l` does mean lazy detach,
    /// CIFS still gets it — removing the flag everywhere would
    /// drop real busy-file safety on the util-linux path.
    #[tokio::test]
    async fn cifs_unmount_keeps_the_lazy_flag_for_plain_umount() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![CommandOutput {
            exit_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_umount_program("/bin/umount".to_string())
            .build();
        let record = built_record("cifs_plain", "192.0.2.30");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        rt.unmount_share(&id).await.unwrap();

        let calls = executor.calls.lock().await;
        let (program, args) = calls.last().expect("umount ran");
        assert_eq!(program, "/bin/umount");
        assert_eq!(args.first().map(String::as_str), Some("-l"));
    }

    /// The refusal has to reach the glass, not just the caller:
    /// the `unmount_failed` event detail is what Activity
    /// renders, and it must be the classified sentence naming
    /// who to stop — not the raw subprocess line, which happens
    /// to contain the same three words and would let an
    /// unclassified failure pass for a classified one.
    #[tokio::test]
    async fn a_busy_unmount_publishes_a_busy_reason() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "umount: /var/lib/evo/music/NAS/Audio: target is busy.",
        )]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_mount_point_check(Arc::new(|_: &Path| true))
            // Stand in for `fuser`: production cannot be asked
            // to have a busy mount to hand, and the holders are
            // the half of the message the operator acts on.
            .with_holder_probe(Arc::new(
                |_: &Path| vec!["4121:mpd".to_string()],
            ))
            .build();
        let record = built_record("busy_event", "192.0.2.31");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let _ = rt.unmount_share(&id).await.unwrap_err();

        let bytes = rt
            .dispatch_verb("network.share.list_events", b"")
            .await
            .unwrap();
        let response: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap();
        let events = response
            .get("envelope")
            .and_then(|e| e.get("events"))
            .and_then(|e| e.as_array())
            .expect("envelope.events array");
        let last = events.last().expect("an event was published");
        assert_eq!(
            last.get("kind").and_then(|v| v.as_str()),
            Some("unmount_failed")
        );
        let detail = last
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            detail.starts_with("unmount refused for share"),
            "the classified sentence reaches the glass, not the \
             subprocess line: {detail}"
        );
        assert!(
            detail.contains("target is busy"),
            "the operator is told what refused: {detail}"
        );
        assert!(detail.contains("4121:mpd"), "and who to stop: {detail}");
    }

    #[tokio::test]
    async fn a_failed_unmount_with_no_live_mount_is_still_failed() {
        // The other direction. If the path is genuinely not a
        // mount point, the failure is real and must not be
        // softened into Mounted.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "umount: /mnt/x: not mounted",
        )]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .build();
        let record = built_record("gone_share", "192.0.2.29");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let _ = rt.unmount_share(&id).await.unwrap_err();
        let g = rt.share_states.lock().await;
        assert_eq!(
            g.get(&id).expect("share state recorded").state,
            MountState::Failed,
            "with no live mount the failure is real and stays Failed"
        );
    }

    #[test]
    fn the_unreachable_poll_is_faster_than_the_remount_cadence() {
        // The whole point of the separate task. If these ever
        // converge, a dialect failure starts storming a NAS.
        // A const block, so converging cadences are a compile
        // error rather than a test that someone can delete.
        const {
            assert!(DEFAULT_UNREACHABLE_POLL_MS < DEFAULT_REMOUNT_CADENCE_MS);
            assert!(DEFAULT_UNREACHABLE_POLL_MS == 5_000);
            assert!(DEFAULT_REMOUNT_CADENCE_MS == 5 * 60 * 1_000);
        }
    }

    #[tokio::test]
    async fn the_poll_pass_retries_an_unreachable_share() {
        // A NAS that comes back must be picked up by the short
        // poll, not waited on for the remount tick.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![success_output()]);
        let rt = build_runtime_host_down(&dir, executor);
        let record = built_record("nas_off", "192.0.2.26");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        let _ = rt.mount_share(&id).await;

        let outcomes = rt.unreachable_poll_pass().await;
        assert_eq!(
            outcomes.len(),
            1,
            "the share waiting on an unanswered host is the poll's business"
        );
        assert_eq!(outcomes[0].share_id, id);
    }

    #[tokio::test]
    async fn the_poll_pass_leaves_every_other_failure_class_alone() {
        // A dialect failure already got an answer from the server.
        // Re-asking it every 5 s is the storm this task must not
        // become, so the poll must not select it.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            failure_output("cifs: bad option 'vers=2.0'"),
            failure_output("cifs: bad option 'vers=2.1'"),
            failure_output("cifs: bad option 'vers=3.0'"),
            failure_output("cifs: bad option 'vers=3.02'"),
            failure_output("cifs: bad option 'vers=3.1.1'"),
        ]);
        // Host answers; the ladder runs and is exhausted.
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_host_reachable(Arc::new(|_: &str, _: u16| true))
            .build();
        let record = built_record("bad_dialects", "192.0.2.27");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        let err = rt.mount_share(&id).await.unwrap_err();
        assert_eq!(err.failure_class(), FailureClass::Transient);

        let outcomes = rt.unreachable_poll_pass().await;
        assert!(
            outcomes.is_empty(),
            "a share that already got an answer keeps the remount cadence"
        );
    }

    #[tokio::test]
    async fn an_unreachable_host_is_not_dialect_exhaustion() {
        // The field case: carrier up, NAS off. The old path walked
        // all five dialects and reported exhaustion, which is a
        // verdict about SMB support the server never gave.
        let dir = tempdir();
        // A ladder that would succeed if it ran at all — so a
        // failure here can only come from the reachability gate.
        let executor = ScriptedExecutor::new(vec![success_output()]);
        let rt = build_runtime_host_down(&dir, executor.clone());
        let record = built_record("nas_off", "192.0.2.23");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        match err {
            MountError::HostUnreachable { ref host, port } => {
                assert_eq!(host, "192.0.2.23");
                assert_eq!(port, 445, "CIFS probes the SMB port");
            }
            other => panic!("expected HostUnreachable, got {other:?}"),
        }
        assert_eq!(
            err.failure_class(),
            FailureClass::Unreachable,
            "an absent host is its own class: retry by asking the host, \
             not by burning a ladder"
        );
    }

    #[tokio::test]
    async fn an_unreachable_host_costs_no_mount_attempt() {
        // The reason the retry cadence stopped being honest: every
        // tick against an absent NAS spent the full ladder and its
        // timeouts. The executor must not be called at all.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![success_output()]);
        let rt = build_runtime_host_down(&dir, executor.clone());
        let record = built_record("nas_off", "192.0.2.24");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let _ = rt.mount_share(&id).await;
        assert_eq!(
            executor.calls.lock().await.len(),
            0,
            "no mount subprocess may run against a host that has not answered"
        );
    }

    #[tokio::test]
    async fn a_reachable_host_still_mounts_normally() {
        // The gate must not become the thing that breaks mounting.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![success_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor.clone())
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_host_reachable(Arc::new(|_: &str, _: u16| true))
            .build();
        let record = built_record("nas_up", "192.0.2.25");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        rt.mount_share(&id).await.expect("reachable host mounts");
        assert!(
            !executor.calls.lock().await.is_empty(),
            "the ladder still runs when the host answers"
        );
    }

    #[tokio::test]
    async fn mount_cifs_probe_exhausted_errors_with_full_attempt_list() {
        let dir = tempdir();
        // All five dialect attempts return a NON-auth failure —
        // otherwise the auth-refusal short-circuit would fire
        // before the ladder is exhausted. Use bad-option style
        // errors to exercise the wire-layer failure path.
        let executor = ScriptedExecutor::new(vec![
            failure_output("cifs: bad option 'vers=2.0'"),
            failure_output("cifs: bad option 'vers=2.1'"),
            failure_output("cifs: bad option 'vers=3.0'"),
            failure_output("cifs: bad option 'vers=3.02'"),
            failure_output("cifs: bad option 'vers=3.1.1'"),
        ]);
        let rt = build_runtime_with_executor(&dir, executor);
        let record = built_record("unreachable", "192.0.2.23");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        match err {
            MountError::DialectProbeExhausted {
                attempted,
                last_error,
            } => {
                assert_eq!(attempted.len(), 5);
                assert_eq!(attempted, CIFS_VERS_PROBE_LADDER);
                assert!(last_error.contains("bad option"));
            }
            other => panic!("expected DialectProbeExhausted, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn mount_cifs_userpassword_auth_refusal_short_circuits_ladder() {
        // A single permission-denied response — since auth-
        // refusal is short-circuited, subsequent dialects are
        // NOT attempted and the error is AuthenticationRefused,
        // not DialectProbeExhausted.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "mount error(13): NT_STATUS_LOGON_FAILURE",
        )]);
        let store = Arc::new(FileCredentialStore::new(dir.clone()));
        store.store_password("auth_key", b"wrong").await.unwrap();
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor.clone())
            .with_credential_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>
            )
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .build();
        let mut record = built_record("auth_share", "192.0.2.99");
        record.credentials = Credentials::UserPassword {
            username: "engineer".to_string(),
            credential_key: "auth_key".to_string(),
            domain: Some("EXAMPLE".to_string()),
        };
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        match err {
            MountError::AuthenticationRefused { .. } => {}
            other => panic!("expected AuthenticationRefused, got {:?}", other),
        }
        let calls = executor.calls.lock().await;
        assert_eq!(
            calls.len(),
            1,
            "auth-refusal must short-circuit before the second dialect",
        );
    }

    #[tokio::test]
    async fn mount_cifs_access_denied_short_circuits_as_auth_refusal() {
        // The live "Audio" failure mode: systemd-mount exit 32
        // with NT_STATUS_ACCESS_DENIED in the journal/stderr —
        // must NOT walk the ladder or surface DialectProbeExhausted.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "mount error(13): NT_STATUS_ACCESS_DENIED",
        )]);
        let store = Arc::new(FileCredentialStore::new(dir.clone()));
        store.store_password("audio_key", b"wrong").await.unwrap();
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor.clone())
            .with_credential_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>
            )
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .build();
        let mut record = built_record("Audio", "192.0.2.30");
        record.credentials = Credentials::UserPassword {
            username: "testuser".to_string(),
            credential_key: "audio_key".to_string(),
            domain: Some("TESTGROUP".to_string()),
        };
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        match err {
            MountError::AuthenticationRefused { .. } => {}
            other => panic!("expected AuthenticationRefused, got {:?}", other),
        }
        assert_eq!(executor.calls.lock().await.len(), 1);
        let msg = format!("{err}");
        assert!(
            !msg.contains("dialect probe exhausted"),
            "auth refusal must not be mislabelled as dialect exhaustion: {msg}"
        );
    }

    #[tokio::test]
    async fn mount_share_adopts_already_mounted_without_executor() {
        // Host mount already active (survived steward restart):
        // mount_share must report Mounted, invoke the executor
        // zero times, and never reach the credential check.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let mount_root = dir.join("NAS").join("Audio");
        std::fs::create_dir_all(&mount_root).unwrap();
        let root_for_check = mount_root.clone();
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor.clone())
            .with_mount_point_check(Arc::new(move |p: &Path| {
                p == root_for_check
            }))
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_200_000))
            .build();
        let mut record = built_record("Audio", "192.0.2.30");
        record.mount_root = mount_root;
        record.persisted_vers = Some("2.0".to_string());
        record.credentials = Credentials::UserPassword {
            username: "testuser".to_string(),
            credential_key: "missing_key_must_not_be_fetched".to_string(),
            domain: Some("TESTGROUP".to_string()),
        };
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let report = rt.mount_share(&id).await.expect("adopt must succeed");
        assert_eq!(report.negotiated_version.as_deref(), Some("2.0"));
        assert!(
            executor.calls.lock().await.is_empty(),
            "already-mounted adopt must not invoke the mount helper"
        );
        let state = {
            let g = rt.share_states.lock().await;
            g.get(&id).map(|e| e.state).expect("state entry")
        };
        assert_eq!(state, MountState::Mounted);
    }

    #[tokio::test]
    async fn dialect_probe_exhausted_display_includes_last_error() {
        let err = MountError::DialectProbeExhausted {
            attempted: vec!["2.0".into(), "2.1".into()],
            last_error: "cifs: bad option 'vers=2.1'".into(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("dialect probe exhausted"));
        assert!(
            msg.contains("bad option"),
            "Display must carry last_error for operator UI: {msg}"
        );
    }

    #[tokio::test]
    async fn mount_missing_share_errors() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let rt = build_runtime_with_executor(&dir, executor);
        let err = rt.mount_share(&ShareId::new_v4()).await.unwrap_err();
        assert!(matches!(err, MountError::ShareNotFound { .. }));
    }

    /// Credential fetcher that always returns caller-supplied
    /// bytes. Used to exercise the UserPassword mount path.
    #[allow(dead_code)]
    struct StaticCredentialFetcher(Vec<u8>);

    #[async_trait]
    impl CredentialFetcher for StaticCredentialFetcher {
        async fn fetch_password(&self, _key: &str) -> Option<Vec<u8>> {
            Some(self.0.clone())
        }
    }

    /// One captured (argv, credentials-file-body) pair from a
    /// `CredsCapturingExecutor` call.
    type CapturedCall = (Vec<String>, Option<String>);

    /// Executor that snapshots the credentials file's contents at
    /// call time before the RAII guard cleans it up. Purely a
    /// test aid so the assertion below can inspect the body
    /// mount.cifs would have seen.
    #[derive(Clone)]
    struct CredsCapturingExecutor {
        captured: Arc<tokio::sync::Mutex<Vec<CapturedCall>>>,
        script: Arc<tokio::sync::Mutex<Vec<CommandOutput>>>,
    }

    impl CredsCapturingExecutor {
        fn new(script: Vec<CommandOutput>) -> Self {
            Self {
                captured: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                script: Arc::new(tokio::sync::Mutex::new(script)),
            }
        }
    }

    #[async_trait]
    impl MountExecutor for CredsCapturingExecutor {
        async fn run(
            &self,
            _program: &str,
            args: &[String],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, MountError> {
            // Look for `credentials=<path>` in args and snapshot
            // the file contents.
            let creds_body = args.iter().find_map(|a| {
                a.split(',').find_map(|opt| {
                    opt.strip_prefix("credentials=")
                        .and_then(|p| std::fs::read_to_string(p).ok())
                })
            });
            self.captured.lock().await.push((args.to_vec(), creds_body));
            self.script
                .lock()
                .await
                .pop()
                .ok_or_else(|| MountError::SubprocessIo("script empty".into()))
        }
    }

    #[tokio::test]
    async fn mount_cifs_userpassword_fetches_and_stages_credentials_file() {
        let dir = tempdir();
        let executor = CredsCapturingExecutor::new(vec![success_output()]);
        let store = Arc::new(FileCredentialStore::new(dir.clone()));
        store.store_password("auth_pw", b"s3cret").await.unwrap();
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::new(executor.clone()))
            .with_credential_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>
            )
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .build();

        let mut record = built_record("auth", "192.0.2.30");
        record.credentials = Credentials::UserPassword {
            username: "engineer".to_string(),
            credential_key: "auth_pw".to_string(),
            domain: Some("EXAMPLE".to_string()),
        };
        record.persisted_vers = Some("3.1.1".to_string());
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        rt.mount_share(&id).await.unwrap();

        let captured = executor.captured.lock().await;
        assert_eq!(captured.len(), 1);
        // Credentials MUST reach mount.cifs via `credentials=<path>`
        // — never as `username=` / `password=` on argv.
        let flat: String = captured[0].0.join(" ");
        assert!(flat.contains("credentials="));
        assert!(!flat.contains("username=engineer"));
        assert!(!flat.contains("password=s3cret"));
        // The staged file body carries the record's identity as
        // key=value lines mount.cifs reads.
        let body = captured[0]
            .1
            .as_ref()
            .expect("credentials file must exist at call time");
        assert!(body.contains("username=engineer\n"));
        assert!(body.contains("password=s3cret\n"));
        assert!(body.contains("domain=EXAMPLE\n"));
    }

    #[tokio::test]
    async fn mount_cifs_userpassword_missing_credential_errors() {
        let dir = tempdir();
        // Executor never fires because we bail before mount.
        let executor = ScriptedExecutor::new(Vec::new());
        // No store is wired — the legacy fixture path. The
        // credential check surfaces CredentialStoreUnavailable
        // to make the "no store" condition operator-visible
        // instead of failing as if the password were merely
        // missing.
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_credentials(Arc::new(NoCredentialFetcher))
            .build();

        let mut record = built_record("auth_missing", "192.0.2.31");
        record.credentials = Credentials::UserPassword {
            username: "engineer".to_string(),
            credential_key: "not_in_vault".to_string(),
            domain: None,
        };
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        assert!(
            matches!(err, MountError::CredentialStoreUnavailable),
            "expected CredentialStoreUnavailable when the runtime was wired without a store; got {err:?}"
        );
    }

    #[test]
    fn build_nfs_mount_args_defaults() {
        let mut record = built_record("nfs", "192.0.2.100");
        record.fstype = FsType::Nfs;
        record.path = "export/music".to_string();
        let expected_mount_root =
            record.mount_root.to_string_lossy().into_owned();
        let args = build_nfs_mount_args(&record);
        assert_eq!(args[0], "--collect");
        assert_eq!(args[1], "--type=nfs");
        assert!(args[2].starts_with("--options="));
        let options = &args[2];
        assert!(options.contains("ro"));
        assert!(options.contains("soft"));
        assert!(options.contains("noauto"));
        // NFS remote is host:/path (colon-separated, path leading /).
        assert_eq!(args[3], "192.0.2.100:/export/music");
        assert_eq!(args[4], expected_mount_root);
    }

    #[test]
    fn build_nfs_mount_args_appends_operator_options() {
        let mut record = built_record("nfs2", "192.0.2.101");
        record.fstype = FsType::Nfs;
        record.path = "/export/music".to_string();
        record.advanced_options = "nfsvers=4.2,rsize=1048576".to_string();
        let args = build_nfs_mount_args(&record);
        let options = &args[2];
        assert!(options.contains("nfsvers=4.2"));
        assert!(options.contains("rsize=1048576"));
        // Absolute paths are preserved as-is (no leading double slash).
        assert_eq!(args[3], "192.0.2.101:/export/music");
    }

    #[test]
    fn the_mpd_prefix_is_what_mpd_holds_not_the_filesystem_path() {
        // The operator invert. `mpc status --format %file%`
        // prints NAS/<alias>/track.flac; comparing that against
        // /var/lib/evo/music/NAS/<alias> never matched, so the
        // stop never fired, the queue was never pruned, the
        // share stayed busy and the unmount met `target is
        // busy`, status 32.
        let prefix = mpd_relative_mount_prefix(&PathBuf::from(
            "/var/lib/evo/music/NAS/Audio",
        ))
        .expect("a share under the NAS root is addressable");
        assert_eq!(prefix, "NAS/Audio");
        assert!(
            !prefix.starts_with('/'),
            "an absolute path is the Bad URI class MPD refuses: {prefix}",
        );

        // What MPD actually reports has to match it.
        let playing = "NAS/Audio/01.flac";
        assert!(
            playing.starts_with(&prefix),
            "the currently-playing file must be recognised as under \
             the share: {playing} vs {prefix}",
        );
        let other = "INTERNAL/keep.flac";
        assert!(
            !other.starts_with(&prefix),
            "and nothing else may be: {other} vs {prefix}",
        );
    }

    #[test]
    fn a_mount_outside_the_nas_root_has_nothing_mpd_can_address() {
        assert_eq!(
            mpd_relative_mount_prefix(&PathBuf::from("/mnt/other")),
            None
        );
        assert_eq!(
            mpd_relative_mount_prefix(&PathBuf::from(NAS_MOUNT_ROOT)),
            Some("NAS".to_string()),
        );
    }

    #[test]
    fn build_umount_args_plain() {
        let args = build_umount_args(
            &PathBuf::from("/var/lib/evo/music/NAS/plain"),
            false,
        );
        assert_eq!(args, vec!["/var/lib/evo/music/NAS/plain".to_string()]);
    }

    #[test]
    fn build_umount_args_lazy_prepends_flag() {
        let args = build_umount_args(
            &PathBuf::from("/var/lib/evo/music/NAS/lazy"),
            true,
        );
        assert_eq!(
            args,
            vec!["-l".to_string(), "/var/lib/evo/music/NAS/lazy".to_string()]
        );
    }

    #[test]
    fn force_detach_runs_umount_l_as_a_child_of_pid_one() {
        let args = build_force_detach_argv(&PathBuf::from(
            "/var/lib/evo/music/NAS/Audio",
        ));
        assert_eq!(
            args,
            vec![
                "/usr/bin/systemd-run".to_string(),
                "--quiet".to_string(),
                "--wait".to_string(),
                "--collect".to_string(),
                "--pipe".to_string(),
                "--working-directory=/".to_string(),
                "--".to_string(),
                "/bin/umount".to_string(),
                "-i".to_string(),
                "-l".to_string(),
                "/var/lib/evo/music/NAS/Audio".to_string(),
            ]
        );
        // `-l` is a lazy detach to util-linux `umount` and
        // `--full` to systemd-umount. It must never reach the
        // latter.
        assert!(!args.iter().any(|s| s.contains("systemd-umount")));
        // And it must never try to enter PID 1's namespace
        // itself: evo.service carries RestrictNamespaces=yes,
        // a sudo child inherits the filter, and setns is EPERM.
        assert!(
            !args.iter().any(|s| s.contains("nsenter")),
            "the sandbox blocks setns; ask PID 1 instead",
        );
    }

    /// `-l` reaches the binary at the end of the wrapper, not
    /// the one the runtime field names. Under sudo wrapping
    /// that field says `sudo`, and a decision taken on it alone
    /// gets production — a non-root service identity — exactly
    /// backwards.
    #[test]
    fn effective_umount_program_looks_past_the_sudo_wrapper() {
        assert_eq!(
            effective_umount_program(
                "sudo",
                &["-n".to_string(), "/usr/bin/systemd-umount".to_string()],
            ),
            "/usr/bin/systemd-umount",
        );
        assert_eq!(
            effective_umount_program("/usr/bin/systemd-umount", &[]),
            "/usr/bin/systemd-umount",
        );
        assert_eq!(effective_umount_program("/bin/umount", &[]), "/bin/umount");
    }

    /// The whole defect in one assertion: `-l` is a lazy detach
    /// to `umount` and `--full` to `systemd-umount`.
    #[test]
    fn umount_flag_l_is_lazy_only_away_from_systemd_umount() {
        assert!(umount_flag_l_is_lazy("/bin/umount"));
        assert!(umount_flag_l_is_lazy("umount"));
        assert!(!umount_flag_l_is_lazy("/usr/bin/systemd-umount"));
        assert!(!umount_flag_l_is_lazy("systemd-umount"));
    }

    /// Both wordings for one refusal: util-linux says `target
    /// is busy`, systemd renders the same EBUSY as `Device or
    /// resource busy`. A classifier that knows only one leaves
    /// half the field reports as unclassified subprocess text.
    #[test]
    fn is_busy_stderr_matches_both_umount_wordings() {
        assert!(is_busy_stderr(
            "umount: /var/lib/evo/music/NAS/Audio: target is busy."
        ));
        assert!(is_busy_stderr(
            "Failed to unmount /var/lib/evo/music/NAS/Audio: \
             Device or resource busy"
        ));
        assert!(is_busy_stderr("umount: /mnt: device is busy"));
        assert!(!is_busy_stderr("umount: /mnt: not mounted or bad option"));
        assert!(!is_busy_stderr(""));
    }

    /// The third holder is only visible in `mpc status` as an
    /// `Updating DB` line, and the settle wait turns on seeing
    /// it.
    #[test]
    fn mpd_status_is_updating_reads_the_updating_db_line() {
        assert!(mpd_status_is_updating(
            "volume: 60%   repeat: off   random: off\n\
             Updating DB (#3) ...\n"
        ));
        assert!(!mpd_status_is_updating(
            "volume: 60%   repeat: off   random: off\n"
        ));
        assert!(!mpd_status_is_updating(""));
    }

    /// A busy refusal is not a broken mount: it must classify
    /// Transient so the retry ladder keeps the share, and its
    /// message must name who to stop — that string is the
    /// `unmount_failed` event reason the glass renders.
    #[test]
    fn busy_names_its_holders_and_classifies_transient() {
        let e = MountError::Busy {
            id: ShareId("s-1".to_string()),
            holders: vec!["4121:mpd".to_string(), "901:bash".to_string()],
        };
        assert_eq!(e.failure_class(), FailureClass::Transient);
        let rendered = format!("{e}");
        assert!(rendered.contains("target is busy"), "{rendered}");
        assert!(rendered.contains("4121:mpd"), "{rendered}");
        assert!(rendered.contains("901:bash"), "{rendered}");

        // Unprivileged fuser can name nobody. The refusal is
        // still a refusal and must still render.
        let blind = MountError::Busy {
            id: ShareId("s-1".to_string()),
            holders: Vec::new(),
        };
        assert_eq!(blind.failure_class(), FailureClass::Transient);
        assert!(!format!("{blind}").contains("held by"));
    }

    #[test]
    fn parse_nfs_version_finds_vers_option() {
        let mounts = "\
proc /proc proc rw,nosuid,nodev,noexec 0 0
192.0.2.100:/export/music /var/lib/evo/music/NAS/nfs nfs4 ro,vers=4.2,rsize=1048576 0 0
";
        assert_eq!(
            parse_nfs_version_from_proc_mounts(
                mounts,
                &PathBuf::from("/var/lib/evo/music/NAS/nfs")
            ),
            Some("4.2".to_string())
        );
    }

    #[test]
    fn parse_nfs_version_finds_nfsvers_option() {
        let mounts = "192.0.2.101:/e /var/lib/evo/music/NAS/alt nfs ro,soft,nfsvers=3 0 0\n";
        assert_eq!(
            parse_nfs_version_from_proc_mounts(
                mounts,
                &PathBuf::from("/var/lib/evo/music/NAS/alt")
            ),
            Some("3".to_string())
        );
    }

    #[test]
    fn parse_nfs_version_returns_none_for_absent_mount() {
        let mounts = "proc /proc proc rw 0 0\n";
        assert_eq!(
            parse_nfs_version_from_proc_mounts(
                mounts,
                &PathBuf::from("/var/lib/evo/music/NAS/missing")
            ),
            None
        );
    }

    #[test]
    fn parse_nfs_version_ignores_non_nfs_fstype_at_same_mount() {
        // A bind-mount at the same target does not confuse the
        // parser — the fstype must be nfs or nfs4.
        let mounts = "/dev/sda1 /var/lib/evo/music/NAS/x ext4 rw 0 0\n";
        assert_eq!(
            parse_nfs_version_from_proc_mounts(
                mounts,
                &PathBuf::from("/var/lib/evo/music/NAS/x")
            ),
            None
        );
    }

    #[tokio::test]
    async fn mount_nfs_single_attempt_success() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![success_output()]);
        let rt = build_runtime_with_executor(&dir, executor.clone());
        let mut record = built_record("nfs_share", "192.0.2.40");
        record.fstype = FsType::Nfs;
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let report = rt.mount_share(&id).await.unwrap();
        assert_eq!(report.share_id, id);
        // /proc/mounts read is best-effort in tests; either
        // Some(<version>) or None is acceptable, only the
        // subprocess call shape matters for this assertion.

        let calls = executor.calls.lock().await;
        assert_eq!(calls.len(), 1, "NFS is single-attempt (no probe ladder)");
        assert_eq!(calls[0].1[0], "--collect");
        assert_eq!(calls[0].1[1], "--type=nfs");

        let after = rt.get_share(&id).await.unwrap().unwrap();
        assert!(after.persisted_vers.is_none(), "NFS never persists vers");
        assert_eq!(after.last_mounted_at_ms, Some(1_700_000_100_000_i64));
    }

    #[tokio::test]
    async fn mount_nfs_failure_returns_mount_failed_error() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "mount.nfs: Connection refused",
        )]);
        let rt = build_runtime_with_executor(&dir, executor);
        let mut record = built_record("nfs_fail", "192.0.2.41");
        record.fstype = FsType::Nfs;
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        match err {
            MountError::MountFailed {
                id: got_id,
                exit_code,
                stderr,
            } => {
                assert_eq!(got_id, id);
                assert_eq!(exit_code, Some(32));
                assert!(stderr.contains("Connection refused"));
            }
            other => panic!("expected MountFailed, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn unmount_cifs_uses_lazy_flag() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![success_output()]);
        let rt = build_runtime_with_executor(&dir, executor.clone());
        let record = built_record("cifs_share", "192.0.2.50");
        let expected_mount_root =
            record.mount_root.to_string_lossy().into_owned();
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        rt.unmount_share(&id).await.unwrap();
        let calls = executor.calls.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1[0], "-l", "CIFS unmount uses lazy detach");
        assert_eq!(calls[0].1[1], expected_mount_root);
    }

    #[tokio::test]
    async fn unmount_nfs_omits_lazy_flag() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![success_output()]);
        let rt = build_runtime_with_executor(&dir, executor.clone());
        let mut record = built_record("nfs_share", "192.0.2.51");
        record.fstype = FsType::Nfs;
        let expected_mount_root =
            record.mount_root.to_string_lossy().into_owned();
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        rt.unmount_share(&id).await.unwrap();
        let calls = executor.calls.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].1[0], expected_mount_root,
            "NFS unmount does NOT use lazy detach"
        );
    }

    #[tokio::test]
    async fn unmount_missing_share_errors() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let rt = build_runtime_with_executor(&dir, executor);
        let err = rt.unmount_share(&ShareId::new_v4()).await.unwrap_err();
        assert!(matches!(err, MountError::ShareNotFound { .. }));
    }

    #[tokio::test]
    async fn unmount_failure_returns_mount_failed_error() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "umount: /var/lib/evo/music/NAS/x: not mounted",
        )]);
        let rt = build_runtime_with_executor(&dir, executor);
        let record = built_record("not_mounted", "192.0.2.52");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        let err = rt.unmount_share(&id).await.unwrap_err();
        assert!(matches!(err, MountError::MountFailed { .. }));
    }

    // -----------------------------------------------------------
    // Ship 2e: Discovery parsing + runtime discovery tests
    // -----------------------------------------------------------

    #[test]
    fn parse_avahi_browse_ignores_non_resolved_and_ipv6() {
        let stdout = "\
+;eth0;IPv4;NAS-A;_smb._tcp;local
+;eth0;IPv6;NAS-A;_smb._tcp;local
=;eth0;IPv4;NAS-A;_smb._tcp;local;nas-a.local;192.0.2.100;445;txt
=;eth0;IPv6;NAS-A;_smb._tcp;local;nas-a.local;fe80::1;445;txt
=;wlan0;IPv4;NAS-B;_smb._tcp;local;nas-b.local;192.0.2.101;445;txt
";
        let hosts = parse_avahi_browse_output(stdout);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0], ("NAS-A".to_string(), "192.0.2.100".to_string()));
        assert_eq!(hosts[1], ("NAS-B".to_string(), "192.0.2.101".to_string()));
    }

    #[test]
    fn parse_avahi_browse_collapses_duplicate_ips_across_interfaces() {
        let stdout = "\
=;eth0;IPv4;NAS-C;_smb._tcp;local;nas-c.local;192.0.2.200;445;txt
=;wlan0;IPv4;NAS-C;_smb._tcp;local;nas-c.local;192.0.2.200;445;txt
";
        let hosts = parse_avahi_browse_output(stdout);
        assert_eq!(hosts.len(), 1);
    }

    #[test]
    fn parse_smbclient_disk_lines_extracts_named_disk_shares() {
        let stdout = concat!(
            "\n",
            "\tSharename       Type      Comment\n",
            "\t---------       ----      -------\n",
            "\tMusic           Disk      family music\n",
            "\tMovies          Disk      film archive\n",
            "\tIPC$            IPC       Remote IPC\n",
            "\tprint$          Disk      Printer Drivers\n",
            "\tUsers           Disk      home folders\n",
            "\n",
            "\tServer               Comment\n",
        );
        let shares = parse_smbclient_disk_lines(stdout);
        // print$ is skipped (ends with $), IPC$ is skipped
        // (not Disk).
        assert_eq!(shares.len(), 3);
        assert_eq!(shares[0].name, "Music");
        assert_eq!(shares[0].comment.as_deref(), Some("family music"));
        assert_eq!(shares[1].name, "Movies");
        assert_eq!(shares[2].name, "Users");
    }

    #[test]
    fn parse_smbclient_dialect_finds_debug_line() {
        let stderr =
            "some debug prefix\nnegotiated dialect[SMB3_11] against nas-a\nmore output\n";
        assert_eq!(
            parse_smbclient_dialect(stderr),
            Some("SMB3_11".to_string())
        );
    }

    #[test]
    fn parse_smbclient_dialect_returns_none_without_marker() {
        assert_eq!(parse_smbclient_dialect("no marker here\n"), None);
    }

    #[test]
    fn build_avahi_browse_args_shape() {
        assert_eq!(
            build_avahi_browse_args(),
            vec!["-trkp".to_string(), "_smb._tcp".to_string()]
        );
    }

    #[test]
    fn build_avahi_browse_args_omits_the_all_services_flag() {
        // The `-a` (all services) flag is mutually exclusive with
        // an explicit service type; avahi-browse exits with "Too
        // many arguments" when both are supplied. A regression
        // adding `-a` back would make every discovery sweep
        // fail at argument-parse time and the background task
        // would report a permanently empty NAS list.
        for arg in build_avahi_browse_args() {
            if let Some(flags) = arg.strip_prefix('-') {
                assert!(
                    !flags.contains('a'),
                    "avahi-browse args must not include the `-a` (all services) flag when a service type is passed; got flag bundle `{arg}`"
                );
            }
        }
    }

    #[test]
    fn build_smbclient_list_args_shape() {
        let args = build_smbclient_list_args("192.0.2.10");
        assert_eq!(args[0], "-N");
        assert_eq!(args[1], "-L");
        assert_eq!(args[2], "192.0.2.10");
        assert_eq!(args[3], "-m");
        assert_eq!(args[4], "SMB3_11");
        assert_eq!(args[5], "--debuglevel=4");
    }

    fn discovery_runtime(
        dir: &Path,
        outputs: Vec<CommandOutput>,
    ) -> (NetworkSharesRuntime, Arc<ScriptedExecutor>) {
        let executor = ScriptedExecutor::new(outputs);
        let rt = NetworkSharesRuntime::builder(dir)
            .unwrap()
            .with_executor(executor.clone())
            .with_avahi_browse_program("avahi-browse".to_string())
            .with_smbclient_program("smbclient".to_string())
            .with_showmount_program("showmount".to_string())
            .with_avahi_browse_timeout_ms(1_000)
            .with_smbclient_timeout_ms(1_000)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .build();
        (rt, executor)
    }

    fn avahi_output(hosts: &[(&str, &str)]) -> CommandOutput {
        let mut buf = String::new();
        for (name, ip) in hosts {
            buf.push_str(&format!(
                "=;eth0;IPv4;{name};_smb._tcp;local;{name}.local;{ip};445;txt\n",
            ));
        }
        CommandOutput {
            exit_code: Some(0),
            stdout: buf.into_bytes(),
            stderr: Vec::new(),
        }
    }

    fn smbclient_output(
        shares: &[(&str, &str)],
        dialect: Option<&str>,
    ) -> CommandOutput {
        let mut stdout = String::new();
        stdout.push_str("\n\tSharename       Type      Comment\n");
        stdout.push_str("\t---------       ----      -------\n");
        for (name, comment) in shares {
            stdout.push_str(&format!("\t{name:15} Disk      {comment}\n"));
        }
        stdout.push('\n');
        let stderr = if let Some(d) = dialect {
            format!("prefix\nnegotiated dialect[{d}] against server\n")
        } else {
            String::new()
        };
        CommandOutput {
            exit_code: Some(0),
            stdout: stdout.into_bytes(),
            stderr: stderr.into_bytes(),
        }
    }

    #[tokio::test]
    async fn list_discovered_empty_before_first_refresh() {
        let dir = tempdir();
        let (rt, _) = discovery_runtime(&dir, Vec::new());
        assert!(rt.list_discovered().await.is_empty());
    }

    #[tokio::test]
    async fn refresh_discovery_finds_and_probes_hosts() {
        let dir = tempdir();
        let (rt, executor) = discovery_runtime(
            &dir,
            vec![
                avahi_output(&[
                    ("NAS-A", "192.0.2.10"),
                    ("NAS-B", "192.0.2.11"),
                ]),
                smbclient_output(
                    &[("Music", "family music"), ("Movies", "film archive")],
                    Some("SMB3_11"),
                ),
                smbclient_output(&[("Users", "home folders")], Some("SMB3_02")),
                success_output(),
            ],
        );

        let list = rt.refresh_discovery().await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "NAS-A");
        assert_eq!(list[0].ip, "192.0.2.10");
        assert_eq!(list[0].advertised_dialect.as_deref(), Some("SMB3_11"));
        assert_eq!(list[0].shares.len(), 2);
        assert_eq!(list[0].shares[0].name, "Music");
        assert_eq!(list[1].name, "NAS-B");
        assert_eq!(list[1].advertised_dialect.as_deref(), Some("SMB3_02"));
        assert_eq!(list[1].shares[0].name, "Users");

        // Cache is populated.
        let cached = rt.list_discovered().await;
        assert_eq!(cached, list);

        let calls = executor.calls.lock().await;
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].0, "avahi-browse");
        assert_eq!(calls[0].1, build_avahi_browse_args());
        assert_eq!(calls[1].0, "smbclient");
        assert_eq!(calls[2].0, "smbclient");
        assert_eq!(calls[3].0, "avahi-browse");
        assert_eq!(calls[3].1, build_avahi_browse_args_for("_nfs._tcp"));
    }

    #[tokio::test]
    async fn refresh_discovery_avahi_failure_keeps_prior_cache() {
        let dir = tempdir();
        let (rt, _) = discovery_runtime(
            &dir,
            vec![
                // First successful round.
                avahi_output(&[("NAS-K", "192.0.2.30")]),
                smbclient_output(&[("Media", "media root")], Some("SMB3_11")),
                success_output(),
                // Second round: avahi-browse fails.
                CommandOutput {
                    exit_code: Some(1),
                    stdout: Vec::new(),
                    stderr: b"avahi bus not available".to_vec(),
                },
            ],
        );

        let first = rt.refresh_discovery().await.unwrap();
        assert_eq!(first.len(), 1);

        let err = rt.refresh_discovery().await.unwrap_err();
        assert!(matches!(err, MountError::MountFailed { .. }));

        // Cache is unchanged: still the first round's result.
        let cached = rt.list_discovered().await;
        assert_eq!(cached, first);
    }

    #[tokio::test]
    async fn refresh_discovery_per_host_smbclient_failure_still_lists_host() {
        let dir = tempdir();
        let (rt, _) = discovery_runtime(
            &dir,
            vec![
                avahi_output(&[
                    ("NAS-OK", "192.0.2.40"),
                    ("NAS-BAD", "192.0.2.41"),
                ]),
                smbclient_output(&[("Music", "ok")], Some("SMB3_11")),
                CommandOutput {
                    exit_code: Some(1),
                    stdout: Vec::new(),
                    stderr: b"connection refused".to_vec(),
                },
                success_output(),
            ],
        );

        let list = rt.refresh_discovery().await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].shares.len(), 1);
        // Bad host still surfaces so the operator can see it.
        assert_eq!(list[1].name, "NAS-BAD");
        assert_eq!(list[1].shares.len(), 0);
        assert!(list[1].advertised_dialect.is_none());
    }

    #[tokio::test]
    async fn refresh_discovery_empty_avahi_returns_empty_result() {
        let dir = tempdir();
        let (rt, _) =
            discovery_runtime(&dir, vec![success_output(), success_output()]);
        let list = rt.refresh_discovery().await.unwrap();
        assert!(list.is_empty());
        assert!(rt.list_discovered().await.is_empty());
    }

    // -----------------------------------------------------------
    // Browse deadline, against a real subprocess.
    //
    // `avahi-browse` is cut off by its deadline on a LAN where it
    // has not finished by then; the deadline ends the browse and
    // discovery keeps the entries already printed. These tests
    // run the production executor against a shell script that
    // stands in for `avahi-browse`, so they see what the executor
    // really returns at the deadline.
    // -----------------------------------------------------------

    /// Serialises the tests that write an executable script and
    /// run it at once. A script exec'd while another thread still
    /// holds a write handle on it fails with `ETXTBSY`.
    #[cfg(unix)]
    static BROWSE_SCRIPT_LOCK: tokio::sync::Mutex<()> =
        tokio::sync::Mutex::const_new(());

    /// One resolved `_smb._tcp` record, as `avahi-browse -p`
    /// prints it.
    #[cfg(unix)]
    const BROWSE_LINE_D: &str =
        "=;eth0;IPv4;NAS-D;_smb._tcp;local;NAS-D.local;192.0.2.60;445;txt";

    /// Write `body` as an executable `/bin/sh` script named
    /// `avahi-browse` in `dir` and return its path. The script
    /// ignores its arguments. Calling it again replaces the script
    /// by rename, so a run that is starting never meets a file
    /// that is still open for writing.
    #[cfg(unix)]
    fn write_browse_script(dir: &Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("avahi-browse");
        let staged = dir.join("avahi-browse.new");
        std::fs::write(&staged, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(
            &staged,
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::rename(&staged, &path).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// A second resolved record, for the tests that change what
    /// the browse prints between sweeps.
    #[cfg(unix)]
    const BROWSE_LINE_E: &str =
        "=;eth0;IPv4;NAS-E;_smb._tcp;local;NAS-E.local;192.0.2.61;445;txt";

    /// A script that prints `line` and keeps listening until the
    /// deadline cuts it off.
    #[cfg(unix)]
    fn listening_with(line: &str) -> String {
        format!("printf '%s\\n' '{line}'\nexec sleep 30")
    }

    /// Names in a discovered list, in order.
    #[cfg(unix)]
    fn nas_names(list: &[DiscoveredNas]) -> Vec<&str> {
        list.iter().map(|n| n.name.as_str()).collect()
    }

    /// A runtime on the production executor. `smbclient` and
    /// `showmount` fail at once, so a discovered host is listed
    /// with no shares.
    #[cfg(unix)]
    fn browse_deadline_runtime(
        dir: &Path,
        avahi_program: String,
        browse_timeout_ms: u64,
    ) -> NetworkSharesRuntime {
        NetworkSharesRuntime::builder(dir)
            .unwrap()
            .with_executor(Arc::new(SubprocessMountExecutor))
            .with_avahi_browse_program(avahi_program)
            .with_smbclient_program("/bin/false".to_string())
            .with_showmount_program("/bin/false".to_string())
            .with_avahi_browse_timeout_ms(browse_timeout_ms)
            .with_smbclient_timeout_ms(2_000)
            .with_mount_timeout_ms(2_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .build()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_keeps_entries_printed_before_the_browse_deadline(
    ) {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(
            &dir,
            &format!("printf '%s\\n' '{BROWSE_LINE_D}'\nexec sleep 30"),
        );
        let rt = browse_deadline_runtime(&dir, program, 400);

        let list = rt
            .refresh_discovery()
            .await
            .expect("a browse deadline keeps the entries already printed");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "NAS-D");
        assert_eq!(list[0].ip, "192.0.2.60");
        assert_eq!(rt.list_discovered().await, list);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_empty_at_the_browse_deadline_is_an_empty_ok() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(&dir, "exec sleep 30");
        let rt = browse_deadline_runtime(&dir, program, 400);

        let list = rt
            .refresh_discovery()
            .await
            .expect("an empty browse at the deadline is not a failure");
        assert!(list.is_empty());
        assert!(rt.list_discovered().await.is_empty());
    }

    // -----------------------------------------------------------
    // The discovered list across sweeps. A browser that is still
    // listening at its deadline and has printed no resolved record
    // says nothing about the LAN, so it leaves the list alone.
    // -----------------------------------------------------------

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_empty_deadline_keeps_the_previous_nas_list() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(&dir, &listening_with(BROWSE_LINE_D));
        let rt = browse_deadline_runtime(&dir, program, 400);
        let first = rt.refresh_discovery().await.unwrap();
        assert_eq!(nas_names(&first), vec!["NAS-D"]);

        // The next sweep: the browser is still listening at its
        // deadline and has printed nothing.
        write_browse_script(&dir, "exec sleep 30");
        let second = rt
            .refresh_discovery()
            .await
            .expect("an empty deadline is not a failure");

        assert_eq!(nas_names(&second), vec!["NAS-D"]);
        assert_eq!(rt.list_discovered().await, first);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_deadline_before_any_resolved_record_keeps_the_previous_nas_list(
    ) {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(&dir, &listening_with(BROWSE_LINE_D));
        let rt = browse_deadline_runtime(&dir, program, 400);
        let first = rt.refresh_discovery().await.unwrap();

        // Found, not yet resolved: complete lines, no `=` record.
        write_browse_script(
            &dir,
            &listening_with("+;eth0;IPv4;NAS-D;_smb._tcp;local"),
        );
        let second = rt.refresh_discovery().await.unwrap();

        assert_eq!(second, first);
        assert_eq!(rt.list_discovered().await, first);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_deadline_with_entries_replaces_the_list() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(&dir, &listening_with(BROWSE_LINE_D));
        let rt = browse_deadline_runtime(&dir, program, 400);
        rt.refresh_discovery().await.unwrap();

        write_browse_script(&dir, &listening_with(BROWSE_LINE_E));
        let second = rt.refresh_discovery().await.unwrap();

        assert_eq!(nas_names(&second), vec!["NAS-E"]);
        assert_eq!(nas_names(&rt.list_discovered().await), vec!["NAS-E"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_deadline_that_resolved_only_this_host_clears_the_list(
    ) {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(&dir, &listening_with(BROWSE_LINE_D));
        let rt = browse_deadline_runtime(&dir, program, 400);
        rt.refresh_discovery().await.unwrap();

        // The browser did resolve something, and it was this
        // device: the LAN has no other NAS.
        write_browse_script(
            &dir,
            &listening_with(
                "=;lo;IPv4;self;_smb._tcp;local;self.local;127.0.0.1;445;txt",
            ),
        );
        let second = rt.refresh_discovery().await.unwrap();

        assert!(second.is_empty());
        assert!(rt.list_discovered().await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_clean_exit_with_no_lines_clears_the_list() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(
            &dir,
            &format!("printf '%s\\n' '{BROWSE_LINE_D}'"),
        );
        let rt = browse_deadline_runtime(&dir, program, 5_000);
        let first = rt.refresh_discovery().await.unwrap();
        assert_eq!(nas_names(&first), vec!["NAS-D"]);

        // An empty LAN: the browser finished, and found nothing.
        write_browse_script(&dir, "exit 0");
        let second = rt.refresh_discovery().await.unwrap();

        assert!(second.is_empty());
        assert!(rt.list_discovered().await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_non_zero_exit_keeps_the_previous_nas_list() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(&dir, &listening_with(BROWSE_LINE_D));
        let rt = browse_deadline_runtime(&dir, program, 400);
        let first = rt.refresh_discovery().await.unwrap();

        write_browse_script(&dir, "echo 'avahi bus not available' >&2\nexit 3");
        let err = rt.refresh_discovery().await.unwrap_err();

        assert!(matches!(err, MountError::MountFailed { .. }), "got {err:?}");
        assert_eq!(rt.list_discovered().await, first);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_spawn_failure_keeps_the_previous_nas_list() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(&dir, &listening_with(BROWSE_LINE_D));
        let rt = browse_deadline_runtime(&dir, program.clone(), 400);
        let first = rt.refresh_discovery().await.unwrap();

        std::fs::remove_file(&program).unwrap();
        let err = rt.refresh_discovery().await.unwrap_err();

        assert!(matches!(err, MountError::SubprocessIo(_)), "got {err:?}");
        assert_eq!(rt.list_discovered().await, first);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_discovery_task_cadence_sweep_keeps_the_list_on_an_empty_deadline(
    ) {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(&dir, &listening_with(BROWSE_LINE_D));
        let rt = Arc::new(browse_deadline_runtime(&dir, program, 300));

        let handle = spawn_discovery_task(
            Arc::clone(&rt),
            std::time::Duration::from_millis(100),
        );
        let mut filled = false;
        for _ in 0..50 {
            if !rt.list_discovered().await.is_empty() {
                filled = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(filled, "the first sweep filled the list");

        // From here every sweep ends at its deadline with nothing
        // printed. Let several cadence sweeps run.
        write_browse_script(&dir, "exec sleep 30");
        tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;
        let after = rt.list_discovered().await;
        handle.abort();

        assert_eq!(nas_names(&after), vec!["NAS-D"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn browse_deadline_drops_a_half_written_last_line() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        // The second record is cut off inside its address column,
        // with eight columns present: parsed as it stands it would
        // list a host at `192.0.2.7`, an address nobody advertised.
        let program = write_browse_script(
            &dir,
            &format!(
                "printf '%s\\n' '{BROWSE_LINE_D}'\n\
                 printf '%s' '=;eth0;IPv4;NAS-P;_smb._tcp;local;NAS-P.local;192.0.2.7'\n\
                 exec sleep 30"
            ),
        );
        let rt = browse_deadline_runtime(&dir, program, 400);

        let list = rt.refresh_discovery().await.unwrap();
        let names: Vec<&str> = list.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["NAS-D"], "only the complete line is kept");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn browse_deadline_kills_the_browser() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let pids = dir.join("pids");
        let program = write_browse_script(
            &dir,
            &format!(
                "echo $$ >> '{}'\nprintf '%s\\n' '{BROWSE_LINE_D}'\nexec sleep 30",
                pids.display()
            ),
        );
        let rt = browse_deadline_runtime(&dir, program, 400);

        // The result is not what this test is about.
        let _ = rt.refresh_discovery().await;

        let recorded = std::fs::read_to_string(&pids).unwrap();
        let pids: Vec<&str> = recorded.lines().collect();
        assert!(!pids.is_empty(), "the browser ran");
        for pid in pids {
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "browser {pid} outlived its deadline"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_browse_that_ends_in_time_is_unchanged() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(
            &dir,
            &format!("printf '%s\\n' '{BROWSE_LINE_D}'"),
        );
        let rt = browse_deadline_runtime(&dir, program, 5_000);

        let list = rt.refresh_discovery().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "NAS-D");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_non_zero_browse_exit_is_still_an_error() {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(
            &dir,
            "echo 'avahi bus not available' >&2\nexit 3",
        );
        let rt = browse_deadline_runtime(&dir, program, 5_000);

        let err = rt.refresh_discovery().await.unwrap_err();
        match err {
            MountError::MountFailed {
                exit_code, stderr, ..
            } => {
                assert_eq!(exit_code, Some(3));
                assert!(stderr.contains("avahi bus not available"));
            }
            other => panic!("expected MountFailed, got {other:?}"),
        }
        assert!(rt.list_discovered().await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_discovery_browse_spawn_error_is_still_an_error() {
        let dir = tempdir();
        let rt = browse_deadline_runtime(
            &dir,
            "/nonexistent/evo-avahi-browse".to_string(),
            5_000,
        );
        let err = rt.refresh_discovery().await.unwrap_err();
        assert!(matches!(err, MountError::SubprocessIo(_)), "got {err:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_discovery_task_eager_sweep_keeps_entries_at_the_browse_deadline(
    ) {
        let _g = BROWSE_SCRIPT_LOCK.lock().await;
        let dir = tempdir();
        let program = write_browse_script(
            &dir,
            &format!("printf '%s\\n' '{BROWSE_LINE_D}'\nexec sleep 30"),
        );
        let rt = Arc::new(browse_deadline_runtime(&dir, program, 400));

        // A long cadence: only the eager first sweep can fill the
        // cache inside this test.
        let handle = spawn_discovery_task(
            Arc::clone(&rt),
            std::time::Duration::from_secs(3_600),
        );
        let mut cache = Vec::new();
        for _ in 0..50 {
            cache = rt.list_discovered().await;
            if !cache.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        handle.abort();

        assert_eq!(cache.len(), 1, "the eager sweep kept the printed entry");
        assert_eq!(cache[0].name, "NAS-D");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_until_deadline_returns_complete_lines_and_flags_the_deadline()
    {
        let out = SubprocessMountExecutor
            .run_until_deadline(
                "/bin/sh",
                &[
                    "-c".to_string(),
                    "printf 'one\\ntwo\\nthr'; echo oops >&2; exec sleep 30"
                        .to_string(),
                ],
                400,
            )
            .await
            .unwrap();
        assert!(out.deadline_hit);
        assert_eq!(out.output.exit_code, None);
        assert_eq!(out.output.stdout, b"one\ntwo\n");
        assert_eq!(out.output.stderr, b"oops\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_until_deadline_a_child_that_exits_in_time_is_not_a_deadline() {
        let out = SubprocessMountExecutor
            .run_until_deadline(
                "/bin/sh",
                &["-c".to_string(), "printf 'one\\n'; exit 3".to_string()],
                5_000,
            )
            .await
            .unwrap();
        assert!(!out.deadline_hit);
        assert_eq!(out.output.exit_code, Some(3));
        assert_eq!(out.output.stdout, b"one\n");
    }

    #[tokio::test]
    async fn run_until_deadline_default_never_reports_a_deadline() {
        let executor = ScriptedExecutor::new(vec![success_output()]);
        let out = executor
            .run_until_deadline("avahi-browse", &[], 1_000)
            .await
            .unwrap();
        assert!(!out.deadline_hit);
        assert_eq!(out.output, success_output());
    }

    /// Pins the mount side: `run` still reports a deadline as an
    /// error and returns no output. Only the browse call has a
    /// deadline that ends it normally.
    #[cfg(unix)]
    #[tokio::test]
    async fn subprocess_executor_run_deadline_is_still_an_error() {
        let err = SubprocessMountExecutor
            .run("sleep", &["2".to_string()], 200)
            .await
            .unwrap_err();
        match err {
            MountError::SubprocessIo(m) => {
                assert!(m.contains("exceeded 200ms deadline"), "got {m}")
            }
            other => panic!("expected SubprocessIo, got {other:?}"),
        }
    }

    #[test]
    fn parse_showmount_exports_keeps_absolute_paths() {
        let exports = parse_showmount_exports(
            "Export list for 192.0.2.50:\n\
             /volume1/music *\n\
             /export/media  192.0.2.0/24\n\
             \n",
        );
        assert_eq!(exports.len(), 2);
        assert_eq!(exports[0].name, "/volume1/music");
        assert_eq!(exports[1].name, "/export/media");
    }

    #[tokio::test]
    async fn refresh_discovery_lists_an_nfs_server_showmount_did_not_see_as_smb(
    ) {
        let dir = tempdir();
        let (rt, executor) = discovery_runtime(
            &dir,
            vec![
                success_output(),
                CommandOutput {
                    exit_code: Some(0),
                    stdout: b"=;eth0;IPv4;NAS-NFS;_nfs._tcp;local;nas-nfs.local;192.0.2.50;2049;txt\n".to_vec(),
                    stderr: Vec::new(),
                },
                CommandOutput {
                    exit_code: Some(0),
                    stdout: b"Export list for 192.0.2.50:\n/volume1/music *\n".to_vec(),
                    stderr: Vec::new(),
                },
            ],
        );
        let list = rt.refresh_discovery().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].fstype, "nfs");
        assert_eq!(list[0].ip, "192.0.2.50");
        assert_eq!(list[0].shares[0].name, "/volume1/music");
        let calls = executor.calls.lock().await;
        assert_eq!(calls[1].1, build_avahi_browse_args_for("_nfs._tcp"));
        assert_eq!(calls[2].0, "showmount");
        assert_eq!(calls[2].1, build_showmount_args("192.0.2.50"));
    }

    // -----------------------------------------------------------
    // Ship 2f: Subject publisher wiring tests
    // -----------------------------------------------------------

    use evo_plugin_sdk::contract::ReportError;
    use std::future::Future;
    use std::pin::Pin;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum AnnouncerCall {
        Announce {
            subject_type: String,
            addressing: ExternalAddressing,
        },
        Retract {
            addressing: ExternalAddressing,
            reason: Option<String>,
        },
        UpdateState {
            addressing: ExternalAddressing,
        },
    }

    struct RecordingAnnouncer {
        calls: Arc<StdMutex<Vec<AnnouncerCall>>>,
        states: Arc<StdMutex<HashMap<ExternalAddressing, serde_json::Value>>>,
    }

    impl RecordingAnnouncer {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Arc::new(StdMutex::new(Vec::new())),
                states: Arc::new(StdMutex::new(HashMap::new())),
            })
        }

        fn calls(&self) -> Vec<AnnouncerCall> {
            self.calls.lock().unwrap().clone()
        }

        fn latest_state(
            &self,
            addressing: &ExternalAddressing,
        ) -> Option<serde_json::Value> {
            self.states.lock().unwrap().get(addressing).cloned()
        }
    }

    impl SubjectAnnouncer for RecordingAnnouncer {
        fn announce<'a>(
            &'a self,
            announcement: SubjectAnnouncement,
        ) -> Pin<Box<dyn Future<Output = Result<(), ReportError>> + Send + 'a>>
        {
            let addressing = announcement.addressings[0].clone();
            self.calls.lock().unwrap().push(AnnouncerCall::Announce {
                subject_type: announcement.subject_type.clone(),
                addressing: addressing.clone(),
            });
            self.states
                .lock()
                .unwrap()
                .insert(addressing, announcement.state);
            Box::pin(async { Ok(()) })
        }

        fn retract<'a>(
            &'a self,
            addressing: ExternalAddressing,
            reason: Option<String>,
        ) -> Pin<Box<dyn Future<Output = Result<(), ReportError>> + Send + 'a>>
        {
            self.calls
                .lock()
                .unwrap()
                .push(AnnouncerCall::Retract { addressing, reason });
            Box::pin(async { Ok(()) })
        }

        fn update_state<'a>(
            &'a self,
            addressing: ExternalAddressing,
            state: serde_json::Value,
        ) -> Pin<Box<dyn Future<Output = Result<(), ReportError>> + Send + 'a>>
        {
            self.calls.lock().unwrap().push(AnnouncerCall::UpdateState {
                addressing: addressing.clone(),
            });
            self.states.lock().unwrap().insert(addressing, state);
            Box::pin(async { Ok(()) })
        }
    }

    async fn drain_scheduled_republishes() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    async fn publisher_runtime(
        dir: &Path,
    ) -> (NetworkSharesRuntime, Arc<RecordingAnnouncer>) {
        let executor = ScriptedExecutor::new(Vec::new());
        let rt = NetworkSharesRuntime::builder(dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let announcer = RecordingAnnouncer::new();
        rt.attach_subject_publisher(announcer.clone())
            .await
            .expect("attach");
        (rt, announcer)
    }

    #[test]
    fn configured_singleton_addressing_shape_is_stable() {
        let a = configured_singleton_addressing();
        assert_eq!(a.scheme, "evo.network.shares.configured");
        assert_eq!(a.value, "local");
    }

    #[test]
    fn discovered_singleton_addressing_shape_is_stable() {
        let a = discovered_singleton_addressing();
        assert_eq!(a.scheme, "evo.network.shares.discovered");
        assert_eq!(a.value, "local");
    }

    #[test]
    fn share_state_addressing_carries_share_id_as_value() {
        let id = ShareId("abc-123".to_string());
        let a = share_state_addressing(&id);
        assert_eq!(a.scheme, "evo.network.share.state");
        assert_eq!(a.value, "abc-123");
    }

    #[tokio::test]
    async fn attach_publisher_announces_both_singletons_on_empty_state() {
        let dir = tempdir();
        let (_rt, announcer) = publisher_runtime(&dir).await;
        let calls = announcer.calls();
        assert!(calls.iter().any(|c| matches!(
            c,
            AnnouncerCall::Announce { subject_type, addressing }
                if subject_type == CONFIGURED_SUBJECT_TYPE
                    && addressing == &configured_singleton_addressing()
        )));
        assert!(calls.iter().any(|c| matches!(
            c,
            AnnouncerCall::Announce { subject_type, addressing }
                if subject_type == DISCOVERED_SUBJECT_TYPE
                    && addressing == &discovered_singleton_addressing()
        )));
    }

    #[tokio::test]
    async fn attach_publisher_announces_one_share_state_per_persisted_record() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        // Seed two shares before attach so the announcer sees a
        // fully populated set.
        let r1 = built_record("Alpha", "192.0.2.10");
        let r2 = built_record("Bravo", "192.0.2.11");
        let id1 = rt.add_share(r1).await.unwrap();
        let id2 = rt.add_share(r2).await.unwrap();

        let announcer = RecordingAnnouncer::new();
        rt.attach_subject_publisher(announcer.clone())
            .await
            .unwrap();

        let calls = announcer.calls();
        let share_announces: Vec<_> = calls
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    AnnouncerCall::Announce { subject_type, .. }
                        if subject_type == SHARE_STATE_SUBJECT_TYPE
                )
            })
            .collect();
        assert_eq!(share_announces.len(), 2);
        for id in [&id1, &id2] {
            assert!(share_announces.iter().any(|c| matches!(
                c,
                AnnouncerCall::Announce { addressing, .. }
                    if addressing == &share_state_addressing(id)
            )));
        }
    }

    #[tokio::test]
    async fn add_share_republishes_configured_and_announces_per_share_subject()
    {
        let dir = tempdir();
        let (rt, announcer) = publisher_runtime(&dir).await;
        let record = built_record("Family NAS", "192.0.2.55");
        let id = rt.add_share(record).await.unwrap();
        drain_scheduled_republishes().await;

        let calls = announcer.calls();
        assert!(calls.iter().any(|c| matches!(
            c,
            AnnouncerCall::UpdateState { addressing }
                if addressing == &configured_singleton_addressing()
        )));
        assert!(calls.iter().any(|c| matches!(
            c,
            AnnouncerCall::Announce { subject_type, addressing }
                if subject_type == SHARE_STATE_SUBJECT_TYPE
                    && addressing == &share_state_addressing(&id)
        )));
    }

    #[tokio::test]
    async fn edit_share_republishes_configured_when_alias_changes() {
        let dir = tempdir();
        let (rt, announcer) = publisher_runtime(&dir).await;
        let record = built_record("OldName", "192.0.2.55");
        let id = rt.add_share(record).await.unwrap();
        drain_scheduled_republishes().await;
        let before_count = announcer.calls().len();

        let edits = ShareEdits {
            alias: Some("NewName".to_string()),
            ..Default::default()
        };
        rt.edit_share(&id, edits).await.unwrap();
        drain_scheduled_republishes().await;

        let after = announcer.calls();
        assert!(after.len() > before_count);
        assert!(after.iter().any(|c| matches!(
            c,
            AnnouncerCall::UpdateState { addressing }
                if addressing == &configured_singleton_addressing()
        )));
        assert!(after.iter().any(|c| matches!(
            c,
            AnnouncerCall::UpdateState { addressing }
                if addressing == &share_state_addressing(&id)
        )));
    }

    #[tokio::test]
    async fn remove_share_republishes_configured_and_retracts_per_share_subject(
    ) {
        let dir = tempdir();
        let (rt, announcer) = publisher_runtime(&dir).await;
        let record = built_record("ToRemove", "192.0.2.55");
        let id = rt.add_share(record).await.unwrap();
        drain_scheduled_republishes().await;

        rt.remove_share(&id).await.unwrap();
        drain_scheduled_republishes().await;

        let calls = announcer.calls();
        assert!(calls.iter().any(|c| matches!(
            c,
            AnnouncerCall::Retract { addressing, .. }
                if addressing == &share_state_addressing(&id)
        )));
    }

    #[tokio::test]
    async fn refresh_discovery_republishes_discovered_singleton() {
        let dir = tempdir();
        // Use a scripted executor that supplies avahi + smbclient
        // outputs so refresh_discovery has something to publish.
        let executor = ScriptedExecutor::new(vec![
            avahi_output(&[("NAS-P", "192.0.2.90")]),
            smbclient_output(&[("Music", "family music")], Some("SMB3_11")),
            success_output(),
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_avahi_browse_program("avahi-browse".to_string())
            .with_smbclient_program("smbclient".to_string())
            .with_showmount_program("showmount".to_string())
            .with_avahi_browse_timeout_ms(1_000)
            .with_smbclient_timeout_ms(1_000)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let announcer = RecordingAnnouncer::new();
        rt.attach_subject_publisher(announcer.clone())
            .await
            .unwrap();

        rt.refresh_discovery().await.unwrap();
        drain_scheduled_republishes().await;

        let calls = announcer.calls();
        assert!(calls.iter().any(|c| matches!(
            c,
            AnnouncerCall::UpdateState { addressing }
                if addressing == &discovered_singleton_addressing()
        )));
        let latest = announcer
            .latest_state(&discovered_singleton_addressing())
            .expect("state stored");
        let nas = latest.get("nas").and_then(|v| v.as_array()).unwrap();
        assert_eq!(nas.len(), 1);
    }

    #[tokio::test]
    async fn mount_share_publishes_mounting_then_mounted_on_success() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![CommandOutput {
            exit_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let record = built_record("MountMe", "192.0.2.60");
        let id = rt.add_share(record).await.unwrap();
        let announcer = RecordingAnnouncer::new();
        rt.attach_subject_publisher(announcer.clone())
            .await
            .unwrap();

        rt.mount_share(&id).await.unwrap();
        drain_scheduled_republishes().await;

        let addressing = share_state_addressing(&id);
        let latest = announcer.latest_state(&addressing).expect("state stored");
        assert_eq!(
            latest.get("state").and_then(|v| v.as_str()),
            Some("mounted")
        );
        assert_eq!(
            latest.get("negotiated_vers").and_then(|v| v.as_str()),
            // Ascending ladder (volumio-evo default): SMB 2.0 is
            // the first dialect attempted, so the first-success
            // test lands here.
            Some("2.0"),
        );

        // Ordering: at least one UpdateState carried the Mounting
        // state and at least one carried Mounted, and Mounting
        // preceded Mounted.
        let mut mounting_at: Option<usize> = None;
        let mut mounted_at: Option<usize> = None;
        // We can't inspect payload for UpdateState in RecordedCall,
        // but the latest stored state proves Mounted was last. The
        // Mounting -> Mounted ordering is enforced by mount_share
        // structurally; here we assert only end state + presence.
        for (i, c) in announcer.calls().iter().enumerate() {
            if let AnnouncerCall::UpdateState { addressing: a } = c {
                if a == &share_state_addressing(&id) {
                    if mounting_at.is_none() {
                        mounting_at = Some(i);
                    }
                    mounted_at = Some(i);
                }
            }
        }
        assert!(mounting_at.is_some());
        assert!(mounted_at.is_some());
        assert!(mounted_at.unwrap() >= mounting_at.unwrap());
        assert!(
            announcer.calls().iter().any(|c| matches!(
                c,
                AnnouncerCall::UpdateState { addressing }
                    if addressing == &configured_singleton_addressing()
            )),
            "Mounted must retick configured so the library re-probes"
        );
    }

    #[tokio::test]
    async fn mount_share_publishes_failed_on_probe_exhausted() {
        let dir = tempdir();
        // Every mount attempt fails with a NON-auth signature so
        // the ladder exhausts (auth-refusal would short-circuit
        // to AuthenticationRefused after one attempt).
        let mut outputs = Vec::new();
        for _ in 0..CIFS_VERS_PROBE_LADDER.len() {
            outputs.push(CommandOutput {
                exit_code: Some(32),
                stdout: Vec::new(),
                stderr: b"cifs: bad option".to_vec(),
            });
        }
        let executor = ScriptedExecutor::new(outputs);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let record = built_record("Broken", "192.0.2.60");
        let id = rt.add_share(record).await.unwrap();
        let announcer = RecordingAnnouncer::new();
        rt.attach_subject_publisher(announcer.clone())
            .await
            .unwrap();

        let _ = rt.mount_share(&id).await;
        drain_scheduled_republishes().await;

        let latest = announcer
            .latest_state(&share_state_addressing(&id))
            .expect("state stored");
        assert_eq!(
            latest.get("state").and_then(|v| v.as_str()),
            Some("failed")
        );
        assert!(latest.get("reason").and_then(|v| v.as_str()).is_some());
    }

    #[tokio::test]
    async fn unmount_share_publishes_unmounted_on_success() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![CommandOutput {
            exit_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let record = built_record("UnmountMe", "192.0.2.60");
        let id = rt.add_share(record).await.unwrap();
        let announcer = RecordingAnnouncer::new();
        rt.attach_subject_publisher(announcer.clone())
            .await
            .unwrap();

        rt.unmount_share(&id).await.unwrap();
        drain_scheduled_republishes().await;

        let latest = announcer
            .latest_state(&share_state_addressing(&id))
            .expect("state stored");
        assert_eq!(
            latest.get("state").and_then(|v| v.as_str()),
            Some("unmounted")
        );
        assert!(
            announcer.calls().iter().any(|c| matches!(
                c,
                AnnouncerCall::UpdateState { addressing }
                    if addressing == &configured_singleton_addressing()
            )),
            "Unmounted must retick configured so the library goes Offline"
        );
    }

    // -----------------------------------------------------------
    // Ship 2g: Lifecycle + verb-dispatch tests
    // -----------------------------------------------------------

    fn ok_mount_output() -> CommandOutput {
        CommandOutput {
            exit_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    fn err_mount_output() -> CommandOutput {
        // Non-auth-signature failure so the dialect probe walks
        // the full ladder in tests exercising the retry path.
        // Auth-refusal now short-circuits mid-ladder; tests that
        // want AuthenticationRefused should craft an auth
        // stderr and assert on the variant directly.
        CommandOutput {
            exit_code: Some(32),
            stdout: Vec::new(),
            stderr: b"cifs: bad option".to_vec(),
        }
    }

    #[tokio::test]
    async fn boot_mount_all_reports_per_share_outcome_success_and_failure() {
        let dir = tempdir();
        // Two shares: first mount succeeds, second exhausts the
        // probe ladder.
        let mut outputs = vec![ok_mount_output()];
        for _ in 0..CIFS_VERS_PROBE_LADDER.len() {
            outputs.push(err_mount_output());
        }
        let executor = ScriptedExecutor::new(outputs);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let good = built_record("Good", "192.0.2.20");
        let bad = built_record("Bad", "192.0.2.21");
        rt.add_share(good).await.unwrap();
        rt.add_share(bad).await.unwrap();

        let report = rt.boot_mount_all().await;
        assert_eq!(report.outcomes.len(), 2);
        assert_eq!(report.success_count(), 1);
        assert_eq!(report.failure_count(), 1);
    }

    /// Reboot-survival regression: a share added under one runtime
    /// instance must be re-mounted by a *fresh* runtime instance
    /// pointing at the same state_dir. This is the substrate the
    /// acceptance walk relies on for "playback survives a device
    /// reboot" — a fresh boot constructs a new runtime and calls
    /// `boot_mount_all`, which must reach every persisted share
    /// even though the current process never saw the `add_share`
    /// call.
    #[tokio::test]
    async fn reboot_survival_fresh_runtime_remounts_persisted_shares() {
        let dir = tempdir();
        // First runtime instance: add a share; it persists to
        // `<state_dir>/network_shares.toml`.
        {
            let rt = NetworkSharesRuntime::builder(&dir)
                .unwrap()
                .with_executor(ScriptedExecutor::new(vec![ok_mount_output()]))
                .with_mount_timeout_ms(1_000)
                .with_now_fn(Arc::new(|| 1_700_000_777_000))
                .build();
            let record = built_record("Persisted", "192.0.2.30");
            rt.add_share(record).await.unwrap();
            // Confirm the record landed in state.
            let g = rt.inner.lock().await;
            assert_eq!(g.state.shares.len(), 1);
        }

        // A second runtime instance built against the SAME
        // state_dir sees the persisted share and mounts it via
        // boot_mount_all — the reboot path.
        let rt2 = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(ScriptedExecutor::new(vec![ok_mount_output()]))
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_888_000))
            .build();
        // Fresh runtime: no share state until boot_mount_all fires
        // — but the persisted TOML is already loaded into
        // `state.shares` at builder time.
        {
            let g = rt2.inner.lock().await;
            assert_eq!(
                g.state.shares.len(),
                1,
                "fresh runtime must hydrate persisted shares from disk"
            );
            assert_eq!(g.state.shares[0].alias, "Persisted");
        }
        let report = rt2.boot_mount_all().await;
        assert_eq!(report.outcomes.len(), 1);
        assert_eq!(
            report.success_count(),
            1,
            "boot_mount_all on a fresh runtime must re-mount every \
             persisted share"
        );
        // Post-boot state: the share is Mounted.
        {
            let g = rt2.share_states.lock().await;
            let entry = g.values().next().expect("post-boot state");
            assert_eq!(entry.state, MountState::Mounted);
        }
    }

    /// The argv the runtime sends and the argv sudoers permits
    /// are one thing, and nothing else checks that.
    ///
    /// Force runs under `sudo -n`, and the grant for it is
    /// argv-scoped precisely because an unscoped `systemd-run`
    /// is a root shell. That makes the two halves a matched pair: a
    /// flag reordered here, or a path edited there, and Force
    /// stops at a sudoers refusal on the box while every test
    /// in this file stays green. This reads the shipped
    /// template and holds them together.
    #[test]
    fn the_force_argv_is_the_argv_sudoers_grants() {
        let argv = build_force_detach_argv(
            &PathBuf::from(NAS_MOUNT_ROOT).join("Audio"),
        );
        // Everything up to the mount point, as sudo matches it:
        // the binary path, then the fixed arguments. argv[0] is
        // already absolute, so nothing is prepended — a bare
        // name here would have sudo resolve it through
        // secure_path and the two halves could disagree.
        assert!(
            argv[0].starts_with('/'),
            "argv[0] must be the absolute path sudoers names: {}",
            argv[0],
        );
        let mut permitted = String::new();
        permitted.push_str(&argv[..argv.len() - 1].join(" "));
        permitted.push(' ');
        permitted.push_str(NAS_MOUNT_ROOT);
        permitted.push_str("/*");

        let template = include_str!("../dist/sudoers.d/evo-network-shares.in");
        assert!(
            template.contains(&permitted),
            "the shipped sudoers grant does not permit the argv \
             Force sends.\n  sends:   {permitted}\n  grant is \
             in dist/sudoers.d/evo-network-shares.in",
        );
    }

    /// Reconnect spends the memory. Otherwise a share forced
    /// off once could never be brought back by the cadence
    /// again, and the operator's own Connect would leave a
    /// stale flag behind it.
    #[tokio::test]
    async fn reconnect_clears_the_forced_off_memory() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            // the force
            CommandOutput {
                exit_code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            // the operator's reconnect
            ok_mount_output(),
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_sudo_wrapping(true)
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .build();
        let record = built_record("forced_then_back", "192.0.2.35");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let payload = serde_json::to_vec(&serde_json::json!({
            "share_id": id,
            "force": true,
        }))
        .unwrap();
        rt.dispatch_verb("network.share.unmount", &payload)
            .await
            .unwrap();
        assert!(
            rt.share_states
                .lock()
                .await
                .get(&id)
                .expect("state")
                .operator_detached,
            "Force records the gesture",
        );

        rt.mount_share(&id).await.expect("reconnect mounts");

        assert!(
            !rt.share_states
                .lock()
                .await
                .get(&id)
                .expect("state")
                .operator_detached,
            "the operator asked for it back; the memory is spent",
        );
    }

    /// Finding 1, on the fleet: a clean Disconnect is undone by
    /// the remount cadence within five minutes.
    ///
    /// `unmount_share` writes Unmounted with no failure class,
    /// and `remount_retry_pass` retries exactly that set. The
    /// operator presses Disconnect, the tile goes Unmounted,
    /// and the share is back on the next tick with no gesture
    /// from anyone. That inverts the accepted Disconnect
    /// contract, and it is live on the shipping stack — Force
    /// stamps the gesture, a plain Disconnect does not.
    #[tokio::test]
    async fn a_clean_disconnect_is_not_undone_by_the_remount_cadence() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            // the Disconnect
            CommandOutput {
                exit_code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            // a mount the cadence would spend if it tried
            ok_mount_output(),
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .build();
        let record = built_record("disconnected", "192.0.2.36");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let payload = serde_json::to_vec(&serde_json::json!({
            "share_id": id,
        }))
        .unwrap();
        rt.dispatch_verb("network.share.unmount", &payload)
            .await
            .unwrap();
        let after_disconnect = executor.calls.lock().await.len();

        rt.remount_retry_pass().await;

        assert_eq!(
            executor.calls.lock().await.len(),
            after_disconnect,
            "the cadence must not put back a share the operator \
             disconnected",
        );
        let g = rt.share_states.lock().await;
        assert_eq!(
            g.get(&id).expect("state").state,
            MountState::Unmounted,
            "Disconnect means disconnected until the operator \
             reconnects",
        );
    }

    /// Force is the operator saying "let go of it". The
    /// remount cadence must not put it straight back.
    ///
    /// `remount_retry_pass` selects Failed **or Unmounted** with
    /// no Permanent class, and a forced detach lands exactly
    /// there: Unmounted, class None. Without a memory of the
    /// operator's gesture the next tick re-mounts the share
    /// they just detached, and the stick they pulled is back on
    /// the glass within the cadence.
    #[tokio::test]
    async fn force_detach_is_not_undone_by_the_remount_cadence() {
        let dir = tempdir();
        // Force succeeds, then the cadence is given a mount that
        // would succeed if it were ever attempted.
        let executor = ScriptedExecutor::new(vec![
            CommandOutput {
                exit_code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            ok_mount_output(),
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_sudo_wrapping(true)
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .build();
        let record = built_record("forced_off", "192.0.2.34");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let payload = serde_json::to_vec(&serde_json::json!({
            "share_id": id,
            "force": true,
        }))
        .unwrap();
        rt.dispatch_verb("network.share.unmount", &payload)
            .await
            .unwrap();
        let calls_after_force = executor.calls.lock().await.len();

        rt.remount_retry_pass().await;

        assert_eq!(
            executor.calls.lock().await.len(),
            calls_after_force,
            "the cadence must not spend a mount on a share the \
             operator forced off",
        );
        let g = rt.share_states.lock().await;
        assert_eq!(
            g.get(&id).expect("state").state,
            MountState::Unmounted,
            "a forced detach stays detached until the operator \
             reconnects",
        );
    }

    #[tokio::test]
    async fn remount_retry_pass_retries_a_transient_failure() {
        let dir = tempdir();
        // Probe ladder exhausted on the first attempt — a wire /
        // negotiation failure, not an auth one — then succeeds.
        // A NAS that was still booting is exactly this shape, and
        // it must come back without the operator.
        let mut outputs = Vec::new();
        for _ in 0..CIFS_VERS_PROBE_LADDER.len() {
            outputs.push(err_mount_output());
        }
        outputs.push(ok_mount_output());
        let executor = ScriptedExecutor::new(outputs);
        // Model the mount table: the path becomes a mount point
        // once the successful mount call has been consumed.
        // Without this the reconcile pass would correctly read a
        // share it just mounted as vanished.
        let exec_for_check = Arc::clone(&executor);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .with_mount_point_check(Arc::new(move |_: &Path| {
                exec_for_check.cursor.load(Ordering::SeqCst)
                    > CIFS_VERS_PROBE_LADDER.len()
            }))
            .build();
        let record = built_record("Retry", "192.0.2.22");
        let id = rt.add_share(record).await.unwrap();

        let _ = rt.mount_share(&id).await;
        {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            assert_eq!(e.state, MountState::Failed);
            assert_eq!(e.failure_class, Some(FailureClass::Transient));
        }

        let outcomes = rt.remount_retry_pass().await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].is_ok());
        {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            assert_eq!(e.state, MountState::Mounted);
            // Mounting clears the class, so a later drop-out is
            // retryable again.
            assert_eq!(e.failure_class, None);
        }

        // Nothing left in a retryable state.
        assert!(rt.remount_retry_pass().await.is_empty());
    }

    /// The remount pass asks the host. It does not re-run the
    /// mount until the host answers.
    ///
    /// A share already waiting on an absent server learns nothing
    /// from another attempt, and getting the same answer costs a
    /// record clone, a mount-table read, a state write and a
    /// republish of the share-state subject. On a cadence, for a
    /// NAS that is simply switched off, that is the glass being
    /// repainted with the same failure for as long as it stays
    /// off.
    #[tokio::test]
    async fn remount_pass_asks_the_host_before_re_running_the_mount() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let exec_for_count = Arc::clone(&executor);
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probes_for_rt = Arc::clone(&probes);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            // The NAS port is down. Carrier says nothing about it.
            .with_host_reachable(Arc::new(move |_: &str, _: u16| {
                probes_for_rt.fetch_add(1, Ordering::SeqCst);
                false
            }))
            .build();
        let record = built_record("Absent", "192.0.2.77");
        let id = rt.add_share(record).await.unwrap();

        // First attempt records the class. This is the tick that
        // is allowed to write state, and it must: skipping it
        // would leave whatever the previous failure was on screen.
        let _ = rt.mount_share(&id).await;
        {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            assert_eq!(e.state, MountState::Failed);
            assert_eq!(e.failure_class, Some(FailureClass::Unreachable));
        }
        let probes_after_first = probes.load(Ordering::SeqCst);

        // A witness for "the mount ran". `mount_share` rewrites the
        // recorded reason on its way past the probe, so a sentinel
        // that survives the pass proves the mount was never
        // entered — which the executor cursor alone cannot show,
        // because `mount_share` short-circuits before the
        // executor too.
        const SENTINEL: &str = "sentinel: written by the test";
        {
            let mut g = rt.share_states.lock().await;
            g.get_mut(&id).unwrap().reason = Some(SENTINEL.to_string());
        }

        let outcomes = rt.remount_retry_pass().await;
        assert_eq!(outcomes.len(), 1, "the share is still reported on");
        assert!(outcomes[0].result.is_err(), "it is still down");

        // The host was asked again.
        assert!(
            probes.load(Ordering::SeqCst) > probes_after_first,
            "the remount pass must ask the host"
        );
        // And the mount was not re-run: no state rewrite, so no
        // republish of the share-state subject either.
        {
            let g = rt.share_states.lock().await;
            assert_eq!(
                g.get(&id).unwrap().reason.as_deref(),
                Some(SENTINEL),
                "the mount must not be re-run while the host is absent"
            );
        }
        // And nothing reached the ladder.
        assert_eq!(
            exec_for_count.cursor.load(Ordering::SeqCst),
            0,
            "no mount may be attempted against an absent host"
        );
    }

    /// Only a share already recorded as waiting is held back.
    ///
    /// A share whose host has just gone down is still classified
    /// from its previous failure, so it goes through the mount
    /// once — that attempt is what records the absent host.
    /// Skipping it on the first tick would leave the operator
    /// looking at a dialect failure for a NAS that is switched
    /// off.
    #[tokio::test]
    async fn a_share_not_yet_recorded_as_waiting_still_gets_its_attempt() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(Arc::new(|_: &str, _: u16| false))
            .build();
        let record = built_record("JustDropped", "192.0.2.79");
        let id = rt.add_share(record).await.unwrap();

        // The share is carrying an earlier, unrelated failure.
        {
            let mut g = rt.share_states.lock().await;
            let e = g.get_mut(&id).unwrap();
            e.state = MountState::Failed;
            e.failure_class = Some(FailureClass::Transient);
            e.reason = Some("an earlier dialect failure".to_string());
        }

        let outcomes = rt.remount_retry_pass().await;
        assert_eq!(outcomes.len(), 1);

        let g = rt.share_states.lock().await;
        let e = g.get(&id).unwrap();
        assert_eq!(
            e.failure_class,
            Some(FailureClass::Unreachable),
            "the attempt must reclassify the share onto the host probe"
        );
        assert_ne!(
            e.reason.as_deref(),
            Some("an earlier dialect failure"),
            "the recorded reason must stop blaming dialects"
        );
    }

    /// And the mount is re-run on the tick after the host answers
    /// — otherwise the skip is just a share that never comes back.
    #[tokio::test]
    async fn remount_pass_re_runs_the_mount_once_the_host_answers() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let exec_for_check = Arc::clone(&executor);
        let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let up_for_rt = Arc::clone(&up);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .with_mount_point_check(Arc::new(move |_: &Path| {
                exec_for_check.cursor.load(Ordering::SeqCst) > 0
            }))
            .with_host_reachable(Arc::new(move |_: &str, _: u16| {
                up_for_rt.load(Ordering::SeqCst)
            }))
            .build();
        let record = built_record("Returns", "192.0.2.78");
        let id = rt.add_share(record).await.unwrap();

        let _ = rt.mount_share(&id).await;
        {
            let g = rt.share_states.lock().await;
            assert_eq!(
                g.get(&id).unwrap().failure_class,
                Some(FailureClass::Unreachable)
            );
        }

        // The NAS comes back.
        up.store(true, Ordering::SeqCst);
        let outcomes = rt.remount_retry_pass().await;
        assert_eq!(outcomes.len(), 1);
        assert!(
            outcomes[0].result.is_ok(),
            "the mount must run once the host answers: {:?}",
            outcomes[0].result
        );
        let g = rt.share_states.lock().await;
        assert_eq!(g.get(&id).unwrap().state, MountState::Mounted);
    }

    #[tokio::test]
    async fn remount_retry_pass_leaves_an_auth_refusal_alone() {
        let dir = tempdir();
        // One permission-denied response. Auth refusal short-
        // circuits the ladder, so this is the only mount call the
        // share should ever generate: the retry pass must not add
        // more. Re-probing a rejected password every cadence tick
        // is a credential storm against the server.
        let executor = ScriptedExecutor::new(vec![failure_output(
            "mount error(13): NT_STATUS_LOGON_FAILURE",
        )]);
        let store = Arc::new(FileCredentialStore::new(dir.clone()));
        store.store_password("storm_key", b"wrong").await.unwrap();
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor.clone())
            .with_credential_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>
            )
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_888_000))
            .build();
        let mut record = built_record("AuthShare", "192.0.2.24");
        record.credentials = Credentials::UserPassword {
            username: "engineer".to_string(),
            credential_key: "storm_key".to_string(),
            domain: None,
        };
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        assert!(matches!(err, MountError::AuthenticationRefused { .. }));
        let calls_after_first = executor.calls.lock().await.len();
        {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            assert_eq!(e.state, MountState::Failed);
            assert_eq!(e.failure_class, Some(FailureClass::Permanent));
        }

        let outcomes = rt.remount_retry_pass().await;
        assert!(
            outcomes.is_empty(),
            "auth-refused share must not be retried, got {outcomes:?}"
        );
        assert_eq!(
            executor.calls.lock().await.len(),
            calls_after_first,
            "retry pass issued a mount call for an auth-refused share"
        );
        {
            let g = rt.share_states.lock().await;
            assert_eq!(g.get(&id).unwrap().state, MountState::Failed);
        }
    }

    #[tokio::test]
    async fn remount_retry_pass_retries_a_transient_nfs_failure() {
        // The other half of the NFS retry contract. A refusal is
        // left alone; a server that was not answering has to come
        // back without the operator, exactly as for CIFS.
        //
        // NFS mounts in a single attempt — no dialect ladder — so
        // this is one failure then one success.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            failure_output("mount.nfs: Connection refused"),
            ok_mount_output(),
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_005_000_000))
            .build();
        let mut record = built_record("NfsTransient", "192.0.2.60");
        record.fstype = FsType::Nfs;
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let _ = rt.mount_share(&id).await;
        {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            assert_eq!(e.state, MountState::Failed);
            assert_eq!(
                e.failure_class,
                Some(FailureClass::Transient),
                "a refused connection is reachability, not authorisation"
            );
        }

        let outcomes = rt.remount_retry_pass().await;
        assert_eq!(outcomes.len(), 1, "a transient NFS failure must retry");
        assert!(outcomes[0].is_ok());
        {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            assert_eq!(e.state, MountState::Mounted);
            assert_eq!(e.failure_class, None);
        }
    }

    #[tokio::test]
    async fn remount_retry_pass_leaves_an_nfs_auth_refusal_alone() {
        let dir = tempdir();
        // NFS refuses with exit 32 / access denied. Same class,
        // same treatment — the retry filter is not a CIFS-only
        // rule.
        let executor = ScriptedExecutor::new(vec![failure_output(
            "mount.nfs: access denied by server while mounting",
        )]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor.clone())
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_999_000))
            .build();
        let mut record = built_record("NfsShare", "192.0.2.25");
        record.fstype = FsType::Nfs;
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();

        let _ = rt.mount_share(&id).await;
        let calls_after_first = executor.calls.lock().await.len();
        {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            assert_eq!(e.state, MountState::Failed);
            assert_eq!(e.failure_class, Some(FailureClass::Permanent));
        }

        assert!(rt.remount_retry_pass().await.is_empty());
        assert_eq!(
            executor.calls.lock().await.len(),
            calls_after_first,
            "retry pass issued a mount call for an NFS auth refusal"
        );
    }

    /// A mount table that follows an unmount/mount cycle.
    ///
    /// The path starts out mounted, stops being a mount point
    /// once the umount call has run, and is a mount point again
    /// after the remount. Without this the check would still say
    /// "mounted" immediately after the unmount, and `mount_share`
    /// would adopt the phantom mount instead of issuing one —
    /// which is the fixture lying, not the code being wrong.
    fn cycling_mount_table(
        executor: &Arc<ScriptedExecutor>,
    ) -> Arc<dyn Fn(&Path) -> bool + Send + Sync> {
        let exec = Arc::clone(executor);
        Arc::new(move |_: &Path| {
            let calls = exec.cursor.load(Ordering::SeqCst);
            calls == 0 || calls >= 2
        })
    }

    /// Programs the executor was asked to run, in order, so a
    /// fixture can say "unmount then mount" rather than "some
    /// number of calls happened".
    async fn programs_run(executor: &Arc<ScriptedExecutor>) -> Vec<String> {
        executor
            .calls
            .lock()
            .await
            .iter()
            .map(|(program, _)| program.clone())
            .collect()
    }

    #[tokio::test]
    async fn material_edit_cycles_a_mount_the_os_still_has_despite_failed() {
        // The case this exists for: the subject says Failed while
        // the mount is still up. Editing the credentials of a
        // share in that condition has to cycle the real mount, or
        // the operator changes a password and the old mount keeps
        // serving.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            ok_mount_output(), // umount
            ok_mount_output(), // remount
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_003_000_000))
            .with_mount_point_check(cycling_mount_table(&executor))
            .build();
        let record = built_record("EditFailed", "192.0.2.40");
        let id = rt.add_share(record).await.unwrap();
        rt.set_share_failed(
            &id,
            &MountError::Timeout {
                id: id.clone(),
                timeout_ms: 1_000,
            },
        )
        .await;

        let changed = rt
            .edit_share(
                &id,
                ShareEdits {
                    host: Some("192.0.2.41".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(changed);

        let programs = programs_run(&executor).await;
        assert_eq!(
            programs,
            vec!["/bin/umount".to_string(), "/bin/mount".to_string()],
            "a material edit over a live OS mount must cycle it"
        );
    }

    #[tokio::test]
    async fn material_edit_cycles_the_happy_path_too() {
        let dir = tempdir();
        let executor =
            ScriptedExecutor::new(vec![ok_mount_output(), ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_003_100_000))
            .with_mount_point_check(cycling_mount_table(&executor))
            .build();
        let record = built_record("EditMounted", "192.0.2.42");
        let id = rt.add_share(record).await.unwrap();
        rt.set_share_state(&id, MountState::Mounted, None, None)
            .await;

        rt.edit_share(
            &id,
            ShareEdits {
                path: Some("Media".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(
            programs_run(&executor).await,
            vec!["/bin/umount".to_string(), "/bin/mount".to_string()]
        );
    }

    #[tokio::test]
    async fn material_edit_does_not_cycle_when_the_os_has_no_mount() {
        // The converse. A subject still claiming Mounted over a
        // path the OS no longer has must not fire a cycle against
        // nothing.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_003_200_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .build();
        let record = built_record("EditStale", "192.0.2.43");
        let id = rt.add_share(record).await.unwrap();
        rt.set_share_state(&id, MountState::Mounted, None, None)
            .await;

        rt.edit_share(
            &id,
            ShareEdits {
                host: Some("192.0.2.44".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(
            programs_run(&executor).await.is_empty(),
            "no OS mount means nothing to cycle"
        );
    }

    #[tokio::test]
    async fn non_material_edit_does_not_cycle() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_003_300_000))
            .with_mount_point_check(Arc::new(|_: &Path| true))
            .build();
        let record = built_record("EditAlias", "192.0.2.45");
        let id = rt.add_share(record).await.unwrap();
        rt.set_share_state(&id, MountState::Mounted, None, None)
            .await;

        rt.edit_share(
            &id,
            ShareEdits {
                alias: Some("Renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(
            programs_run(&executor).await.is_empty(),
            "an alias change is cosmetic; the mount must not move"
        );
    }

    #[tokio::test]
    async fn material_edit_cycles_an_nfs_mount_the_os_still_has() {
        // Same gate, no filesystem-specific branch.
        let dir = tempdir();
        let executor =
            ScriptedExecutor::new(vec![ok_mount_output(), ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_003_400_000))
            .with_mount_point_check(cycling_mount_table(&executor))
            .build();
        let mut record = built_record("EditNfs", "192.0.2.46");
        record.fstype = FsType::Nfs;
        let id = rt.add_share(record).await.unwrap();
        rt.set_share_failed(
            &id,
            &MountError::Timeout {
                id: id.clone(),
                timeout_ms: 1_000,
            },
        )
        .await;

        rt.edit_share(
            &id,
            ShareEdits {
                path: Some("/export/media".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(
            programs_run(&executor).await,
            vec!["/bin/umount".to_string(), "/bin/mount".to_string()]
        );
    }

    /// An L3 gate with a fixed answer.
    fn l3_gate_fixed(up: bool) -> L3Gate {
        Arc::new(move || Box::pin(async move { up }))
    }

    #[tokio::test]
    async fn boot_mount_skips_every_share_when_there_is_no_l3() {
        // Mounting before the link is up spends the whole dialect
        // ladder failing against a host that is not reachable
        // yet, and leaves the operator looking at a broken
        // library on a device that was merely booting faster than
        // its network.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_004_000_000))
            .with_l3_gate(l3_gate_fixed(false))
            // Short bound so the fixture does not sit for a
            // minute proving a negative.
            .with_l3_wait_ms(0)
            .build();
        rt.add_share(built_record("NoLink", "192.0.2.50"))
            .await
            .unwrap();

        let report = rt.boot_mount_all().await;

        assert!(report.outcomes.is_empty(), "no L3 means no boot mount");
        assert!(
            programs_run(&executor).await.is_empty(),
            "no L3 must mean zero mount helper calls, got {:?}",
            programs_run(&executor).await
        );
    }

    #[tokio::test]
    async fn boot_mount_skips_an_nfs_share_when_there_is_no_l3() {
        // The gate sits above the filesystem split, so this is
        // the same assertion as the CIFS case: without a link,
        // zero mount helper calls. Pinned separately so a future
        // per-filesystem boot path cannot quietly bypass it.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_005_100_000))
            .with_l3_gate(l3_gate_fixed(false))
            .with_l3_wait_ms(0)
            .build();
        let mut record = built_record("NfsNoLink", "192.0.2.61");
        record.fstype = FsType::Nfs;
        rt.add_share(record).await.unwrap();

        let report = rt.boot_mount_all().await;

        assert!(report.outcomes.is_empty());
        assert!(
            programs_run(&executor).await.is_empty(),
            "no L3 must mean zero mount helper calls for NFS too"
        );
    }

    #[tokio::test]
    async fn boot_mount_runs_the_normal_path_once_l3_is_up() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_004_100_000))
            .with_l3_gate(l3_gate_fixed(true))
            .build();
        let id = rt
            .add_share(built_record("HasLink", "192.0.2.51"))
            .await
            .unwrap();

        let report = rt.boot_mount_all().await;

        assert_eq!(report.outcomes.len(), 1);
        assert_eq!(
            programs_run(&executor).await,
            vec!["/bin/mount".to_string()]
        );
        let g = rt.share_states.lock().await;
        assert_eq!(g.get(&id).unwrap().state, MountState::Mounted);
    }

    #[tokio::test]
    async fn boot_mount_proceeds_when_l3_arrives_during_the_wait() {
        // The ordinary boot race: the plugin is up before the
        // link is. The wait is the point — the shares must mount
        // once it lands, not be skipped because the first check
        // was early.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let up = Arc::new(AtomicBool::new(false));
        let up_for_gate = Arc::clone(&up);
        let gate: L3Gate = Arc::new(move || {
            let flag = Arc::clone(&up_for_gate);
            Box::pin(async move { flag.load(Ordering::SeqCst) })
        });
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_004_200_000))
            .with_l3_gate(gate)
            .with_l3_wait_ms(5_000)
            .build();
        rt.add_share(built_record("LateLink", "192.0.2.52"))
            .await
            .unwrap();

        // Link comes up shortly after boot-mount starts waiting.
        let flip = Arc::clone(&up);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            flip.store(true, Ordering::SeqCst);
        });

        let report = rt.boot_mount_all().await;
        assert_eq!(report.outcomes.len(), 1);
        assert_eq!(
            programs_run(&executor).await,
            vec!["/bin/mount".to_string()]
        );
    }

    #[tokio::test]
    async fn boot_mount_gives_up_within_its_bound() {
        // The wait is bounded, so the detached boot task cannot
        // sit forever on a device with no network. Readiness is
        // never behind it either way — boot-mount is spawned
        // detached — but an unbounded wait would leak a task per
        // restart.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_004_300_000))
            .with_l3_gate(l3_gate_fixed(false))
            .with_l3_wait_ms(1_200)
            .build();
        rt.add_share(built_record("NeverLink", "192.0.2.53"))
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let report = rt.boot_mount_all().await;
        let waited = started.elapsed();

        assert!(report.outcomes.is_empty());
        assert!(
            waited < std::time::Duration::from_secs(5),
            "boot-mount must give up on its bound, waited {waited:?}"
        );
    }

    #[tokio::test]
    async fn boot_mount_without_a_gate_is_unchanged() {
        // A runtime built without a gate behaves as it always
        // did. Every existing fixture depends on this.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_004_400_000))
            .build();
        rt.add_share(built_record("NoGate", "192.0.2.54"))
            .await
            .unwrap();

        let report = rt.boot_mount_all().await;
        assert_eq!(report.outcomes.len(), 1);
    }

    #[tokio::test]
    async fn reconcile_marks_a_vanished_mount_unmounted() {
        // The cable came out, or the NAS went away. The subject
        // must stop claiming the share is mounted — otherwise the
        // operator is told a working library is there while every
        // read fails.
        let dir = tempdir();
        let live = Arc::new(AtomicBool::new(true));
        let live_for_check = Arc::clone(&live);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(ScriptedExecutor::new(vec![ok_mount_output()]))
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_002_000_000))
            .with_mount_point_check(Arc::new(move |_: &Path| {
                live_for_check.load(Ordering::SeqCst)
            }))
            .build();
        let record = built_record("Vanish", "192.0.2.30");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        // Adopted from the live mount table.
        rt.reconcile_os_mount_states().await;
        {
            let g = rt.share_states.lock().await;
            assert_eq!(g.get(&id).unwrap().state, MountState::Mounted);
        }

        // The mount goes away underneath us.
        live.store(false, Ordering::SeqCst);
        rt.reconcile_os_mount_states().await;
        {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            assert_eq!(e.state, MountState::Unmounted);
            assert!(
                e.reason
                    .as_deref()
                    .unwrap_or_default()
                    .contains("no longer present"),
                "reason must say why, got {:?}",
                e.reason
            );
            // Not a failure — nothing to skip on the retry pass,
            // so a transient disappearance recovers on its own.
            assert_eq!(e.failure_class, None);
        }
    }

    #[tokio::test]
    async fn reconcile_leaves_a_live_mount_alone() {
        let dir = tempdir();
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(ScriptedExecutor::new(vec![ok_mount_output()]))
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_002_100_000))
            .with_mount_point_check(Arc::new(|_: &Path| true))
            .build();
        let record = built_record("Live", "192.0.2.31");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        rt.reconcile_os_mount_states().await;
        let first = {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            (e.state, e.last_transition_at_ms)
        };
        assert_eq!(first.0, MountState::Mounted);

        // A second pass over an unchanged mount table must not
        // transition anything.
        rt.reconcile_os_mount_states().await;
        {
            let g = rt.share_states.lock().await;
            let e = g.get(&id).unwrap();
            assert_eq!(e.state, MountState::Mounted);
            assert_eq!(e.last_transition_at_ms, first.1);
            assert_eq!(e.reason, None);
        }
    }

    #[tokio::test]
    async fn reconcile_does_not_flip_a_share_that_is_mounting() {
        // The mount point legitimately does not exist yet while
        // the helper is running. Marking it down here would flap
        // the subject on every reconcile landing mid-attempt.
        let dir = tempdir();
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(ScriptedExecutor::new(vec![ok_mount_output()]))
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_002_200_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .build();
        let record = built_record("InFlight", "192.0.2.32");
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        rt.set_share_state(&id, MountState::Mounting, None, None)
            .await;

        rt.reconcile_os_mount_states().await;
        {
            let g = rt.share_states.lock().await;
            assert_eq!(g.get(&id).unwrap().state, MountState::Mounting);
        }
    }

    #[tokio::test]
    async fn reconcile_marks_a_vanished_nfs_mount_unmounted() {
        // Same truth source, same treatment. A stale Mounted is
        // as much a lie for NFS as for CIFS.
        let dir = tempdir();
        let live = Arc::new(AtomicBool::new(true));
        let live_for_check = Arc::clone(&live);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(ScriptedExecutor::new(vec![ok_mount_output()]))
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_002_300_000))
            .with_mount_point_check(Arc::new(move |_: &Path| {
                live_for_check.load(Ordering::SeqCst)
            }))
            .build();
        let mut record = built_record("VanishNfs", "192.0.2.33");
        record.fstype = FsType::Nfs;
        let id = record.share_id.clone();
        rt.add_share(record).await.unwrap();
        rt.reconcile_os_mount_states().await;
        {
            let g = rt.share_states.lock().await;
            assert_eq!(g.get(&id).unwrap().state, MountState::Mounted);
        }

        live.store(false, Ordering::SeqCst);
        rt.reconcile_os_mount_states().await;
        {
            let g = rt.share_states.lock().await;
            assert_eq!(g.get(&id).unwrap().state, MountState::Unmounted);
        }
    }

    #[tokio::test]
    async fn remount_retry_pass_adopt_wins_over_a_stale_failed() {
        let dir = tempdir();
        // The share is recorded Failed, but the OS says the mount
        // is live. Adoption runs before candidate selection, so
        // the share must come out Mounted and generate no mount
        // call — regardless of how it failed.
        let executor = ScriptedExecutor::new(vec![failure_output(
            "mount error(13): NT_STATUS_LOGON_FAILURE",
        )]);
        let record = built_record("Adopted", "192.0.2.26");
        let mount_root = record.mount_root.clone();
        let id = record.share_id.clone();
        // The OS reports this share's mount point as live.
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor.clone())
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_001_000_000))
            .with_mount_point_check(Arc::new(move |p: &Path| {
                p == mount_root.as_path()
            }))
            .build();
        rt.add_share(record).await.unwrap();
        rt.set_share_failed(
            &id,
            &MountError::AuthenticationRefused {
                id: id.clone(),
                exit_code: Some(13),
                stderr: "NT_STATUS_LOGON_FAILURE".to_string(),
            },
        )
        .await;

        let calls_before = executor.calls.lock().await.len();
        let outcomes = rt.remount_retry_pass().await;
        assert!(outcomes.is_empty(), "adopted share must not be retried");
        assert_eq!(executor.calls.lock().await.len(), calls_before);
        {
            let g = rt.share_states.lock().await;
            assert_eq!(g.get(&id).unwrap().state, MountState::Mounted);
        }
    }

    #[tokio::test]
    async fn spawn_remount_task_fires_on_cadence() {
        let dir = tempdir();
        let mut outputs = Vec::new();
        for _ in 0..CIFS_VERS_PROBE_LADDER.len() {
            outputs.push(err_mount_output());
        }
        outputs.push(ok_mount_output());
        let executor = ScriptedExecutor::new(outputs);
        // Same mount-table model as the retry fixture: once the
        // successful mount is consumed the path is live, so later
        // cadence ticks reconcile it as mounted rather than
        // re-mounting a share that is already up.
        let exec_for_check = Arc::clone(&executor);
        let rt = Arc::new(
            NetworkSharesRuntime::builder(&dir)
                .unwrap()
                .with_executor(executor)
                .with_mount_timeout_ms(1_000)
                .with_now_fn(Arc::new(|| 1_700_000_777_000))
                .with_mount_point_check(Arc::new(move |_: &Path| {
                    exec_for_check.cursor.load(Ordering::SeqCst)
                        > CIFS_VERS_PROBE_LADDER.len()
                }))
                .build(),
        );
        let record = built_record("SpawnRetry", "192.0.2.23");
        let id = rt.add_share(record).await.unwrap();
        let _ = rt.mount_share(&id).await;
        {
            let g = rt.share_states.lock().await;
            assert_eq!(g.get(&id).unwrap().state, MountState::Failed);
        }

        let handle = spawn_remount_task(
            Arc::clone(&rt),
            std::time::Duration::from_millis(30),
        );
        // Sleep long enough for one cadence tick.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        handle.abort();

        let g = rt.share_states.lock().await;
        assert_eq!(g.get(&id).unwrap().state, MountState::Mounted);
    }

    #[tokio::test]
    async fn spawn_discovery_task_fires_on_cadence() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            avahi_output(&[("NAS-DT", "192.0.2.55")]),
            smbclient_output(&[("Music", "family music")], Some("SMB3_11")),
            success_output(),
        ]);
        let rt = Arc::new(
            NetworkSharesRuntime::builder(&dir)
                .unwrap()
                .with_executor(executor)
                .with_avahi_browse_program("avahi-browse".to_string())
                .with_smbclient_program("smbclient".to_string())
                .with_avahi_browse_timeout_ms(500)
                .with_smbclient_timeout_ms(500)
                .with_mount_timeout_ms(500)
                .with_now_fn(Arc::new(|| 1_700_000_777_000))
                .build(),
        );
        assert!(rt.list_discovered().await.is_empty());

        let handle = spawn_discovery_task(
            Arc::clone(&rt),
            std::time::Duration::from_millis(30),
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        handle.abort();

        let cache = rt.list_discovered().await;
        assert_eq!(cache.len(), 1);
        assert_eq!(cache[0].name, "NAS-DT");
    }

    #[test]
    fn is_network_shares_verb_recognises_declared_ops_and_rejects_others() {
        for op in NETWORK_SHARES_VERBS {
            assert!(
                is_network_shares_verb(op),
                "verb {op} should be recognised"
            );
        }
        assert!(!is_network_shares_verb("network.share.reboot"));
        assert!(!is_network_shares_verb("network.wifi.connect"));
        assert!(!is_network_shares_verb(""));
    }

    #[tokio::test]
    async fn dispatch_verb_unknown_request_type_returns_error() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let err = rt
            .dispatch_verb("network.share.bogus", b"{}")
            .await
            .unwrap_err();
        assert!(matches!(err, VerbDispatchError::UnknownRequestType { .. }));
    }

    #[tokio::test]
    async fn dispatch_verb_bad_payload_returns_decode_error() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let err = rt
            .dispatch_verb("network.share.mount", b"not json")
            .await
            .unwrap_err();
        assert!(matches!(err, VerbDispatchError::PayloadDecode { .. }));
    }

    #[tokio::test]
    async fn add_whose_mount_fails_keeps_the_record_and_names_the_failure() {
        // A mount that failed for a reason the operator can act
        // on keeps the share: they retry with
        // `network.share.mount`. The add still
        // answers Ok, and the body carries the reason so the
        // glass can render it not-ok instead of a bare success.
        let dir = tempdir();
        let mut outputs = Vec::new();
        for _ in 0..CIFS_VERS_PROBE_LADDER.len() {
            outputs.push(err_mount_output());
        }
        let executor = ScriptedExecutor::new(outputs);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let req = AddShareRequest {
            alias: "Fails To Mount".to_string(),
            fstype: FsType::Cifs,
            host: "192.0.2.31".to_string(),
            path: "Music".to_string(),
            credentials: Credentials::Guest,
            advanced_options: String::new(),
            password: None,
        };
        let payload = serde_json::to_vec(&req).unwrap();

        let bytes = rt
            .dispatch_verb("network.share.add", &payload)
            .await
            .expect("a failed mount is not a failed add");
        let response: AddShareResponse =
            serde_json::from_slice(&bytes).unwrap();

        let named = response
            .mount_error
            .as_deref()
            .expect("the body names the failed mount");
        assert!(
            named.contains("dialect probe exhausted"),
            "the body names what actually failed: {named:?}",
        );
        assert!(
            // The Display carries `last_error` on purpose, so
            // the operator never sees a bare ladder list without
            // the helper's own reason.
            named.contains("cifs: bad option"),
            "and carries the helper's reason with it: {named:?}",
        );
        assert!(
            response.mount_report.is_none(),
            "there is no report when the mount did not land",
        );
        let configured = rt.list_configured().await.unwrap();
        assert!(
            configured.iter().any(|r| r.share_id == response.share_id),
            "the record stays so the operator can retry the mount: {:?}",
            configured.iter().map(|r| &r.alias).collect::<Vec<_>>(),
        );
    }

    /// Empty vault, UserPassword: Connect raises no card and
    /// the share stays Unmounted.
    ///
    /// This path used to open a password card, so a share with
    /// no stored secret asked for one on Connect, on boot
    /// remount, and on every restart after an overlay. The
    /// operator now stocks the secret in Add / Edit, and
    /// mounting spends what is already in the vault or refuses
    /// and says which key is missing.
    #[tokio::test]
    async fn an_empty_vault_connect_raises_no_card_and_stays_unmounted() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        // A real store, wired and empty. Without one the path
        // short-circuits on CredentialStoreUnavailable and never
        // reaches the question this pin is about.
        let store = Arc::new(FileCredentialStore::new(dir.join("creds")));
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_credential_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>
            )
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .build();

        let mut record = built_record("empty_vault", "192.0.2.40");
        record.credentials = Credentials::UserPassword {
            username: "someone".to_string(),
            credential_key: "share_empty_vault".to_string(),
            domain: None,
        };
        let id = record.share_id.clone();
        rt.add_share(record).await.ok();

        let err = rt
            .mount_share(&id)
            .await
            .expect_err("an empty vault cannot mount");
        assert!(
            matches!(err, MountError::CredentialMissing { .. }),
            "the refusal names the missing credential: {err:?}",
        );
        assert!(
            executor.calls.lock().await.is_empty(),
            "no mount helper is spent on a share with no secret",
        );

        let g = rt.share_states.lock().await;
        let entry = g.get(&id).expect("state recorded");
        assert_eq!(
            entry.state,
            MountState::Unmounted,
            "an empty vault stays Unmounted, not Failed",
        );
        assert_eq!(
            entry.failure_class,
            Some(FailureClass::Permanent),
            "no cadence storm against a share with no secret",
        );
    }

    /// The structural half: this plugin holds no prompter, so a
    /// card cannot rise from any path in it.
    ///
    /// The behavioural pin above proves one route is quiet.
    /// This one proves there is no route: no prompt is raised
    /// and no prompter is held anywhere in the runtime. It is
    /// what reddens if a later sitting wires one back in
    /// without opening this row.
    #[test]
    fn the_shares_runtime_holds_no_password_prompter() {
        let src = include_str!("runtime.rs");
        // Inside the module's own code, not in the prose that
        // explains why the prompter is gone.
        let code: String = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        // Built at runtime, not written out: a literal here
        // would be a hit on this file and the pin would fail on
        // itself.
        let forbidden = [
            format!("prompt_{}(", "password"),
            format!("request_from_{}(", "operator"),
            format!("request_user_{}(", "interaction"),
        ];
        for forbidden in forbidden {
            assert!(
                !code.contains(&forbidden),
                "network.shares must raise no password card, and \
                 `{forbidden}` is a call that raises one",
            );
        }
    }

    #[tokio::test]
    async fn add_with_password_on_the_dialog_stocks_the_vault_and_does_not_prompt(
    ) {
        // Windows / Volumio path: the secret arrives on the Add
        // payload. The vault is stocked before mount. The prompt
        // bus is not consulted. The share record never carries
        // the secret.
        let dir = tempdir();
        let creds_root = dir.join("credentials");
        std::fs::create_dir_all(&creds_root).unwrap();
        let store = Arc::new(FileCredentialStore::new(creds_root));
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_credential_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>
            )
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let payload = serde_json::to_vec(&serde_json::json!({
            "alias": "Dialog Secret",
            "fstype": "cifs",
            "host": "192.0.2.33",
            "path": "Music",
            "credentials": {
                "kind": "user_password",
                "username": "op",
                "credential_key": "share.dialog_secret"
            },
            "advanced_options": "",
            "password": "s3cret"
        }))
        .unwrap();

        let bytes = rt
            .dispatch_verb("network.share.add", &payload)
            .await
            .expect("a stocked add mounts without a prompt");
        let response: AddShareResponse =
            serde_json::from_slice(&bytes).unwrap();
        assert!(response.mount_error.is_none(), "{response:?}");
        assert!(response.mount_report.is_some());
        // No prompt card is possible here any more: this plugin
        // holds no prompter at all, and the structural pin
        // below keeps it that way. What this still proves is
        // the half that matters to the operator — the dialog's
        // secret reached the vault and the mount spent it.

        let stored = store
            .fetch_password("share.dialog_secret")
            .await
            .expect("vaulted");
        assert_eq!(stored, b"s3cret");
        let toml = std::fs::read_to_string(dir.join(NETWORK_SHARES_FILE))
            .expect("share record");
        assert!(
            !toml.contains("s3cret"),
            "the secret must not land on the share record: {toml}"
        );
    }

    #[tokio::test]
    async fn dispatch_verb_add_mounts_and_returns_share_id_and_report() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let req = AddShareRequest {
            alias: "Verb Add".to_string(),
            fstype: FsType::Cifs,
            host: "192.0.2.30".to_string(),
            path: "Music".to_string(),
            credentials: Credentials::Guest,
            advanced_options: String::new(),
            password: None,
        };
        let payload = serde_json::to_vec(&req).unwrap();
        let bytes = rt
            .dispatch_verb("network.share.add", &payload)
            .await
            .unwrap();
        let response: AddShareResponse =
            serde_json::from_slice(&bytes).unwrap();
        assert!(response.mount_report.is_some());
        assert!(response.mount_error.is_none());
        // Record landed in configured list.
        let configured = rt.list_configured().await.unwrap();
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].share_id, response.share_id);
    }

    #[tokio::test]
    async fn dispatch_verb_mount_and_unmount_round_trip() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            ok_mount_output(), // mount call
            ok_mount_output(), // unmount call
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let record = built_record("VerbMount", "192.0.2.40");
        let id = rt.add_share(record).await.unwrap();

        let mount_req = MountShareRequest {
            share_id: id.clone(),
        };
        let mount_payload = serde_json::to_vec(&mount_req).unwrap();
        let mount_bytes = rt
            .dispatch_verb("network.share.mount", &mount_payload)
            .await
            .unwrap();
        let mount_resp: MountShareResponse =
            serde_json::from_slice(&mount_bytes).unwrap();
        assert_eq!(mount_resp.report.share_id, id);

        let unmount_req = UnmountShareRequest {
            share_id: id.clone(),
            force: None,
        };
        let unmount_payload = serde_json::to_vec(&unmount_req).unwrap();
        let unmount_bytes = rt
            .dispatch_verb("network.share.unmount", &unmount_payload)
            .await
            .unwrap();
        let _: UnmountShareResponse =
            serde_json::from_slice(&unmount_bytes).unwrap();
    }

    #[tokio::test]
    async fn dispatch_verb_edit_reports_changed_true_on_alias_edit() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let record = built_record("EditMe", "192.0.2.50");
        let id = rt.add_share(record).await.unwrap();

        let req = EditShareRequest {
            share_id: id.clone(),
            edits: ShareEdits {
                alias: Some("EditedName".to_string()),
                ..Default::default()
            },
        };
        let payload = serde_json::to_vec(&req).unwrap();
        let bytes = rt
            .dispatch_verb("network.share.edit", &payload)
            .await
            .unwrap();
        let response: EditShareResponse =
            serde_json::from_slice(&bytes).unwrap();
        assert!(response.changed);
    }

    #[tokio::test]
    async fn dispatch_verb_remove_returns_removed_record() {
        let dir = tempdir();
        // Unmount refused, but the OS has no mount (default
        // test check). The row still drops — already gone.
        let executor = ScriptedExecutor::new(vec![err_mount_output()]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let record = built_record("Removable", "192.0.2.60");
        let id = rt.add_share(record).await.unwrap();

        let req = RemoveShareRequest {
            share_id: id.clone(),
        };
        let payload = serde_json::to_vec(&req).unwrap();
        let bytes = rt
            .dispatch_verb("network.share.remove", &payload)
            .await
            .unwrap();
        let response: RemoveShareResponse =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(response.removed_record.share_id, id);
        assert!(rt.list_configured().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn remove_keeps_the_record_when_the_os_still_has_the_mount() {
        // Field 2026-09-20 .24: Remove of playing NFS deleted
        // the row, published unmount_failed, left the mount.
        // Sources said none yet; Activity said failed to
        // disconnect. The OS is the authority: a live mount
        // keeps the record so the operator can see it and retry.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "umount: /mnt/x: target is busy",
        )]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .with_mount_point_check(Arc::new(|_: &Path| true))
            .build();
        let mut record = built_record("NFS", "192.0.2.61");
        record.fstype = FsType::Nfs;
        let id = rt.add_share(record).await.unwrap();

        let req = RemoveShareRequest {
            share_id: id.clone(),
        };
        let payload = serde_json::to_vec(&req).unwrap();
        let err = rt
            .dispatch_verb("network.share.remove", &payload)
            .await
            .expect_err("a live mount must refuse Remove");
        assert!(
            matches!(err, VerbDispatchError::Mount(MountError::Busy { .. })),
            "Remove names the unmount refusal, classified: {err:?}"
        );
        let configured = rt.list_configured().await.unwrap();
        assert_eq!(
            configured.len(),
            1,
            "the row stays so Sources can still show the share"
        );
        assert_eq!(configured[0].share_id, id);
    }

    #[tokio::test]
    async fn dispatch_verb_discovery_refresh_returns_nas_list() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            avahi_output(&[("NAS-VD", "192.0.2.70")]),
            smbclient_output(&[("Music", "family music")], Some("SMB3_11")),
            success_output(),
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_avahi_browse_program("avahi-browse".to_string())
            .with_smbclient_program("smbclient".to_string())
            .with_avahi_browse_timeout_ms(500)
            .with_smbclient_timeout_ms(500)
            .with_mount_timeout_ms(500)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let bytes = rt
            .dispatch_verb("network.discovery.refresh", b"")
            .await
            .unwrap();
        let response: RefreshDiscoveryResponse =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(response.nas.len(), 1);
        assert_eq!(response.nas[0].name, "NAS-VD");
    }

    #[tokio::test]
    async fn dispatch_verb_list_events_empty_ring_returns_empty_envelope() {
        // A freshly-built runtime has no lifecycle events yet.
        // The read verb must still succeed and return an empty
        // events list — a UI that seeds from this call and then
        // subscribes must see zero history followed by zero live
        // events without special-casing "verb succeeded but no
        // envelope".
        //
        // Wire decode goes through `serde_json::Value` rather
        // than a typed `ListEventsResponse`: `ShareEvent.kind` is
        // `&'static str` (a static-string discriminant), which
        // does not round-trip through `Deserialize` — the
        // envelope is a producer-only type.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let bytes = rt
            .dispatch_verb("network.share.list_events", b"")
            .await
            .unwrap();
        let response: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap();
        let events = response
            .get("envelope")
            .and_then(|e| e.get("events"))
            .and_then(|e| e.as_array())
            .expect("envelope.events array");
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn dispatch_verb_list_events_returns_ring_snapshot_after_lifecycle_events(
    ) {
        // After a successful mount followed by an unmount, the
        // read verb must return the events in insertion order
        // (oldest first) with the same shape the subject seed
        // announce publishes. This is the load-bearing property
        // the Sources Activity panel depends on: read-then-
        // subscribe with byte-identical decoder for both surfaces.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            ok_mount_output(), // mount call
            ok_mount_output(), // unmount call
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_777_000))
            .build();
        let record = built_record("VerbEvents", "192.0.2.50");
        let id = rt.add_share(record).await.unwrap();

        let mount_req = MountShareRequest {
            share_id: id.clone(),
        };
        let mount_payload = serde_json::to_vec(&mount_req).unwrap();
        rt.dispatch_verb("network.share.mount", &mount_payload)
            .await
            .unwrap();

        let unmount_req = UnmountShareRequest {
            share_id: id.clone(),
            force: None,
        };
        let unmount_payload = serde_json::to_vec(&unmount_req).unwrap();
        rt.dispatch_verb("network.share.unmount", &unmount_payload)
            .await
            .unwrap();

        let bytes = rt
            .dispatch_verb("network.share.list_events", b"")
            .await
            .unwrap();
        let response: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap();
        let events = response
            .get("envelope")
            .and_then(|e| e.get("events"))
            .and_then(|e| e.as_array())
            .expect("envelope.events array");
        // add_share performs an implicit mount too, so the ring
        // carries the whole lifecycle burst — the assertion is on
        // the shape (non-empty, insertion order, matching share)
        // rather than an exact count, so a future add-time /
        // mount-time refactor does not break this test.
        assert!(!events.is_empty());
        assert!(events
            .iter()
            .all(|e| e.get("share_id").and_then(|v| v.as_str())
                == Some(id.0.as_str())));
        // Chronological order preserved by the ring.
        let ats: Vec<u64> = events
            .iter()
            .filter_map(|e| e.get("at_ms").and_then(|v| v.as_u64()))
            .collect();
        let mut sorted = ats.clone();
        sorted.sort();
        assert_eq!(ats, sorted, "ring must be oldest-first");
        // The final event on this ring is an unmount success.
        assert_eq!(
            events
                .last()
                .and_then(|e| e.get("kind"))
                .and_then(|v| v.as_str()),
            Some("unmounted")
        );
    }

    // ---- An unreachable host is a class wherever it is seen ----

    /// A clock the test moves by hand.
    fn manual_clock(
        start_ms: u64,
    ) -> (
        Arc<std::sync::atomic::AtomicU64>,
        Arc<dyn Fn() -> u64 + Send + Sync>,
    ) {
        let at = Arc::new(std::sync::atomic::AtomicU64::new(start_ms));
        let read = Arc::clone(&at);
        (at, Arc::new(move || read.load(Ordering::SeqCst)))
    }

    /// A host probe that answers while `up` is set, and counts the
    /// questions.
    fn switchable_host(
        up: &Arc<AtomicBool>,
        asked: &Arc<AtomicUsize>,
    ) -> HostReachableProbe {
        let up = Arc::clone(up);
        let asked = Arc::clone(asked);
        Arc::new(move |_: &str, _: u16| {
            asked.fetch_add(1, Ordering::SeqCst);
            up.load(Ordering::SeqCst)
        })
    }

    /// A host probe that answers the first question only: the NAS
    /// was there for the gate and went away during the attempt.
    fn host_gone_after_gate() -> HostReachableProbe {
        let asked = Arc::new(AtomicUsize::new(0));
        Arc::new(move |_: &str, _: u16| {
            asked.fetch_add(1, Ordering::SeqCst) == 0
        })
    }

    /// An executor whose every run hits its deadline.
    struct TimingOutExecutor {
        runs: AtomicUsize,
    }

    #[async_trait]
    impl MountExecutor for TimingOutExecutor {
        async fn run(
            &self,
            _program: &str,
            _args: &[String],
            timeout_ms: u64,
        ) -> Result<CommandOutput, MountError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Err(MountError::Timeout {
                id: ShareId::new_v4(),
                timeout_ms,
            })
        }
    }

    async fn class_of(
        rt: &NetworkSharesRuntime,
        id: &ShareId,
    ) -> (MountState, Option<FailureClass>) {
        let g = rt.share_states.lock().await;
        let e = g.get(id).expect("state entry");
        (e.state, e.failure_class)
    }

    #[tokio::test]
    async fn a_host_that_stops_answering_mid_attempt_ends_the_ladder() {
        // The gate saw the NAS; the attempt did not. Without a
        // second question the ladder walks all five dialects and
        // reports exhaustion, and the share waits five minutes.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            failure_output("mount error(112): Host is down"),
            failure_output("mount error(112): Host is down"),
            failure_output("mount error(112): Host is down"),
            failure_output("mount error(112): Host is down"),
            failure_output("mount error(112): Host is down"),
        ]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(host_gone_after_gate())
            .build();
        let record = built_record("flapping", "192.0.2.80");
        let id = rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        match err {
            MountError::HostUnreachable { ref host, port } => {
                assert_eq!(host, "192.0.2.80");
                assert_eq!(port, 445);
            }
            ref other => panic!("expected HostUnreachable, got {other:?}"),
        }
        assert_eq!(
            executor.cursor.load(Ordering::SeqCst),
            1,
            "one attempt, then the host is asked and the ladder stops"
        );
        assert_eq!(
            class_of(&rt, &id).await,
            (MountState::Failed, Some(FailureClass::Unreachable)),
            "the share goes to the short poll, not the remount cadence"
        );
    }

    #[tokio::test]
    async fn a_timed_out_attempt_against_a_gone_host_is_unreachable() {
        let dir = tempdir();
        let executor = Arc::new(TimingOutExecutor {
            runs: AtomicUsize::new(0),
        });
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(host_gone_after_gate())
            .build();
        let id = rt
            .add_share(built_record("stalled", "192.0.2.81"))
            .await
            .unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        assert!(
            matches!(err, MountError::HostUnreachable { .. }),
            "a timeout against a host that has gone is an absent host, got {err:?}"
        );
        assert_eq!(executor.runs.load(Ordering::SeqCst), 1);
        assert_eq!(
            class_of(&rt, &id).await,
            (MountState::Failed, Some(FailureClass::Unreachable))
        );
    }

    #[tokio::test]
    async fn a_timed_out_attempt_against_a_live_host_stays_a_timeout() {
        // The second question only changes the answer when the host
        // has gone. A server that answers and then stalls a mount
        // is still a timeout, and keeps the remount cadence.
        let dir = tempdir();
        let executor = Arc::new(TimingOutExecutor {
            runs: AtomicUsize::new(0),
        });
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(Arc::new(|_: &str, _: u16| true))
            .build();
        let id = rt
            .add_share(built_record("slow", "192.0.2.82"))
            .await
            .unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        assert!(matches!(err, MountError::Timeout { .. }), "got {err:?}");
        assert_eq!(
            class_of(&rt, &id).await,
            (MountState::Failed, Some(FailureClass::Transient))
        );
    }

    #[tokio::test]
    async fn an_nfs_attempt_against_a_gone_host_is_unreachable() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "mount.nfs: Connection timed out",
        )]);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(host_gone_after_gate())
            .build();
        let mut record = built_record("nfs_flapping", "192.0.2.83");
        record.fstype = FsType::Nfs;
        let id = rt.add_share(record).await.unwrap();

        let err = rt.mount_share(&id).await.unwrap_err();
        match err {
            MountError::HostUnreachable { port, .. } => assert_eq!(port, 2049),
            ref other => panic!("expected HostUnreachable, got {other:?}"),
        }
        assert_eq!(executor.cursor.load(Ordering::SeqCst), 1);
        assert_eq!(
            class_of(&rt, &id).await,
            (MountState::Failed, Some(FailureClass::Unreachable))
        );
    }

    /// A runtime whose boot gave up waiting for L3: every share is
    /// still as load seeded it, with no class.
    async fn booted_without_l3(
        dir: &Path,
        executor: Arc<dyn MountExecutor>,
        up: &Arc<AtomicBool>,
        asked: &Arc<AtomicUsize>,
        now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> (NetworkSharesRuntime, ShareId) {
        let rt = NetworkSharesRuntime::builder(dir)
            .unwrap()
            .with_executor(executor)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(now)
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(switchable_host(up, asked))
            .with_l3_gate(l3_gate_fixed(false))
            .with_l3_wait_ms(1)
            .build();
        let id = rt
            .add_share(built_record("seeded", "192.0.2.84"))
            .await
            .unwrap();
        let report = rt.boot_mount_all().await;
        assert!(report.outcomes.is_empty(), "boot gave up on L3");
        assert_eq!(class_of(&rt, &id).await, (MountState::Unmounted, None));
        (rt, id)
    }

    #[tokio::test]
    async fn a_share_boot_never_reached_is_asked_about_on_the_next_poll() {
        // Carrier came up after the boot wait; the NAS port is
        // down. The share must not wait for the five-minute tick
        // to be asked about.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let up = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(AtomicUsize::new(0));
        let (clock, now) = manual_clock(1_700_000_000_000);
        let (rt, id) = booted_without_l3(
            &dir,
            Arc::clone(&executor) as Arc<dyn MountExecutor>,
            &up,
            &asked,
            now,
        )
        .await;

        clock.fetch_add(61_000, Ordering::SeqCst);
        let outcomes = rt.unreachable_poll_pass().await;
        assert_eq!(outcomes.len(), 1, "one poll takes the share");
        assert!(matches!(
            outcomes[0].result,
            Err(MountError::HostUnreachable { .. })
        ));
        assert_eq!(
            class_of(&rt, &id).await,
            (MountState::Failed, Some(FailureClass::Unreachable))
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1, "one question");
        assert_eq!(
            executor.cursor.load(Ordering::SeqCst),
            0,
            "no mount subprocess against an absent host"
        );
    }

    #[tokio::test]
    async fn a_share_boot_never_reached_mounts_on_the_next_poll_once_its_host_answers(
    ) {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let up = Arc::new(AtomicBool::new(true));
        let asked = Arc::new(AtomicUsize::new(0));
        let (clock, now) = manual_clock(1_700_000_000_000);
        let (rt, id) = booted_without_l3(
            &dir,
            Arc::clone(&executor) as Arc<dyn MountExecutor>,
            &up,
            &asked,
            now,
        )
        .await;

        clock.fetch_add(61_000, Ordering::SeqCst);
        let outcomes = rt.unreachable_poll_pass().await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].result.is_ok(), "{:?}", outcomes[0].result);
        assert_eq!(class_of(&rt, &id).await, (MountState::Mounted, None));
        assert_eq!(executor.cursor.load(Ordering::SeqCst), 1, "one mount");
    }

    #[tokio::test]
    async fn the_poll_leaves_unattempted_shares_to_the_boot_sweep() {
        // Until boot has attempted every share, a share with no
        // class is the sweep's to attempt. The poll stepping in
        // would race it.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(Vec::new());
        let up = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(AtomicUsize::new(0));
        let (clock, now) = manual_clock(1_700_000_000_000);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(now)
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(switchable_host(&up, &asked))
            .build();
        let id = rt
            .add_share(built_record("waiting", "192.0.2.85"))
            .await
            .unwrap();

        clock.fetch_add(61_000, Ordering::SeqCst);
        assert!(rt.unreachable_poll_pass().await.is_empty());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(class_of(&rt, &id).await, (MountState::Unmounted, None));
    }

    #[tokio::test]
    async fn a_mount_found_gone_with_its_host_down_is_unreachable_on_the_next_poll(
    ) {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![ok_mount_output()]);
        let up = Arc::new(AtomicBool::new(true));
        let asked = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicBool::new(false));
        let live_for_rt = Arc::clone(&live);
        let (clock, now) = manual_clock(1_700_000_000_000);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(now)
            .with_mount_point_check(Arc::new(move |_: &Path| {
                live_for_rt.load(Ordering::SeqCst)
            }))
            .with_host_reachable(switchable_host(&up, &asked))
            .build();
        let id = rt
            .add_share(built_record("dropped", "192.0.2.86"))
            .await
            .unwrap();
        let report = rt.boot_mount_all().await;
        assert_eq!(report.success_count(), 1);
        live.store(true, Ordering::SeqCst);
        assert_eq!(class_of(&rt, &id).await.0, MountState::Mounted);

        // The mount goes and the NAS port with it.
        live.store(false, Ordering::SeqCst);
        up.store(false, Ordering::SeqCst);
        clock.fetch_add(10_000, Ordering::SeqCst);

        // The pass that finds it gone leaves it: Disconnect writes
        // the same Unmounted before it marks the share as the
        // operator's, and the poll must not mount it in between.
        assert!(rt.unreachable_poll_pass().await.is_empty());
        assert_eq!(class_of(&rt, &id).await, (MountState::Unmounted, None));

        // The next poll asks the host and records the answer.
        clock.fetch_add(DEFAULT_UNREACHABLE_POLL_MS, Ordering::SeqCst);
        let outcomes = rt.unreachable_poll_pass().await;
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            class_of(&rt, &id).await,
            (MountState::Failed, Some(FailureClass::Unreachable))
        );
        assert_eq!(
            executor.cursor.load(Ordering::SeqCst),
            1,
            "only the boot mount reached a subprocess"
        );
    }

    #[tokio::test]
    async fn a_dialect_refusal_from_a_live_host_is_not_re_asked_by_the_poll() {
        // The host answered and refused every dialect. The full
        // ladder still runs — asking the host between dialects
        // changes nothing while it answers — and the share keeps
        // the remount cadence.
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            failure_output("cifs: bad option 'vers=2.0'"),
            failure_output("cifs: bad option 'vers=2.1'"),
            failure_output("cifs: bad option 'vers=3.0'"),
            failure_output("cifs: bad option 'vers=3.02'"),
            failure_output("cifs: bad option 'vers=3.1.1'"),
        ]);
        let up = Arc::new(AtomicBool::new(true));
        let asked = Arc::new(AtomicUsize::new(0));
        let (clock, now) = manual_clock(1_700_000_000_000);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(now)
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(switchable_host(&up, &asked))
            .build();
        let id = rt
            .add_share(built_record("old_nas", "192.0.2.87"))
            .await
            .unwrap();
        let report = rt.boot_mount_all().await;
        assert!(matches!(
            report.outcomes[0].result,
            Err(MountError::DialectProbeExhausted { .. })
        ));
        assert_eq!(executor.cursor.load(Ordering::SeqCst), 5, "full ladder");
        assert_eq!(
            class_of(&rt, &id).await,
            (MountState::Failed, Some(FailureClass::Transient))
        );

        clock.fetch_add(61_000, Ordering::SeqCst);
        assert!(rt.unreachable_poll_pass().await.is_empty());
        assert_eq!(
            executor.cursor.load(Ordering::SeqCst),
            5,
            "the poll makes no extra attempt"
        );
    }

    #[tokio::test]
    async fn an_auth_refusal_is_not_re_asked_by_the_poll() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![failure_output(
            "mount error(13): Permission denied",
        )]);
        let up = Arc::new(AtomicBool::new(true));
        let asked = Arc::new(AtomicUsize::new(0));
        let (clock, now) = manual_clock(1_700_000_000_000);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(now)
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(switchable_host(&up, &asked))
            .build();
        let id = rt
            .add_share(built_record("refused", "192.0.2.88"))
            .await
            .unwrap();
        let report = rt.boot_mount_all().await;
        assert!(matches!(
            report.outcomes[0].result,
            Err(MountError::AuthenticationRefused { .. })
        ));
        assert_eq!(
            class_of(&rt, &id).await,
            (MountState::Failed, Some(FailureClass::Permanent))
        );

        clock.fetch_add(61_000, Ordering::SeqCst);
        assert!(rt.unreachable_poll_pass().await.is_empty());
        assert_eq!(executor.cursor.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_disconnected_share_is_not_taken_by_the_poll() {
        let dir = tempdir();
        let executor = ScriptedExecutor::new(vec![
            // the boot mount
            ok_mount_output(),
            // the Disconnect
            ok_mount_output(),
            // a mount the poll would spend if it tried
            ok_mount_output(),
        ]);
        let up = Arc::new(AtomicBool::new(true));
        let asked = Arc::new(AtomicUsize::new(0));
        let (clock, now) = manual_clock(1_700_000_000_000);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(Arc::clone(&executor) as Arc<dyn MountExecutor>)
            .with_mount_timeout_ms(1_000)
            .with_now_fn(now)
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(switchable_host(&up, &asked))
            .build();
        let id = rt
            .add_share(built_record("off", "192.0.2.89"))
            .await
            .unwrap();
        assert_eq!(rt.boot_mount_all().await.success_count(), 1);

        let payload =
            serde_json::to_vec(&serde_json::json!({ "share_id": id })).unwrap();
        rt.dispatch_verb("network.share.unmount", &payload)
            .await
            .unwrap();
        let after_disconnect = executor.cursor.load(Ordering::SeqCst);

        clock.fetch_add(61_000, Ordering::SeqCst);
        assert!(rt.unreachable_poll_pass().await.is_empty());
        assert_eq!(executor.cursor.load(Ordering::SeqCst), after_disconnect);
        assert_eq!(class_of(&rt, &id).await, (MountState::Unmounted, None));
    }

    #[tokio::test]
    async fn the_host_probe_runs_off_the_async_workers() {
        // The production probe blocks on name resolution and a
        // connect timeout. It must not hold the thread the runtime
        // drives futures on.
        let dir = tempdir();
        let test_thread = std::thread::current().id();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_for_rt = Arc::clone(&seen);
        let rt = NetworkSharesRuntime::builder(&dir)
            .unwrap()
            .with_executor(ScriptedExecutor::new(Vec::new()))
            .with_mount_timeout_ms(1_000)
            .with_now_fn(Arc::new(|| 1_700_000_100_000))
            .with_mount_point_check(Arc::new(|_: &Path| false))
            .with_host_reachable(Arc::new(move |_: &str, _: u16| {
                seen_for_rt
                    .lock()
                    .unwrap()
                    .push(std::thread::current().id());
                false
            }))
            .build();
        let id = rt
            .add_share(built_record("probed", "192.0.2.90"))
            .await
            .unwrap();

        let _ = rt.mount_share(&id).await;
        let _ = rt.remount_retry_pass().await;

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the gate and the remount pass both asked");
        assert!(
            seen.iter().all(|t| *t != test_thread),
            "every probe ran on a blocking thread"
        );
    }
}
