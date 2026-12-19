// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! Library shelf — verb handlers + three subjects.
//!
//! Realises the `audio.library.v1` catalogue contract. Owns the
//! source registry surface (verbs to register / inspect /
//! probe / wake / update / remove library sources), the browse +
//! search verbs, and the three subjects
//! (`audio_library_sources`, `audio_library_state`,
//! `audio_library_scan_progress`).
//!
//! # Verb surface (8)
//!
//! - `library.list_sources` — full source registry snapshot.
//! - `library.add_source` — register a new source.
//! - `library.remove_source` — deregister; floor-protected.
//! - `library.probe_source` — immediate reachability probe.
//! - `library.wake_source` — type-specific recovery attempt.
//! - `library.update_source` — trigger MPD update / rescan.
//! - `library.browse_library` — directory-tree walk; serves
//!   stale cache when source is Offline.
//! - `library.search_library` — query via MPD search/find or
//!   the cloud native search (cloud substrate is a follow-on
//!   primitive; this implementation delegates to local for now).
//!
//! # Catalogue acceptance rows honoured
//!
//! - `source-offline-never-triggers-update`: the update_source
//!   verb refuses with `source_offline` when the source's state
//!   is Offline. The acceptance row's structural protection
//!   against Volumio's wipe-on-remount anti-pattern.
//! - `sticker-is-availability-source-of-truth`: per-item
//!   availability comes from the sticker via the queue's
//!   resolver path.
//! - `cloud-default-scan-policy-is-lazy`: cloud sources default
//!   to LazyBrowseDriven; eager_incremental requires the
//!   `cloud_eager_scan_acknowledged: true` flag on add_source.
//! - `source-supervisor-per-source-isolation`: each source has
//!   its own probe + state machine in the registry; this module
//!   reads via the registry's snapshot API.
//! - `library-state-subject-published-on-load-and-every-source-transition`:
//!   the audio_library_sources subject refreshes on every
//!   source registry change.
//! - `local-internal-source-is-non-removable`: remove_source
//!   refuses on the LOCAL_INTERNAL_SOURCE_ID.
//! - `browse-library-returns-stale-cache-when-source-offline`:
//!   browse against Offline source returns the cached listing
//!   with stale:true; no refusal.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

use evo_plugin_sdk::contract::{
    shelf_dispatch::{ShelfDispatchError, ShelfRequestDispatcher},
    ExternalAddressing, SubjectAnnouncement, SubjectAnnouncer,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;

use crate::mpd::{MpdConnection, MpdLibraryEntry, MpdSearchField};
use crate::source_registry::{
    default_probe_cadence_for, default_scan_policy_for,
    make_local_internal_record, probe_source, ScanPolicy, SourceKind,
    SourceRecord, SourceRegistry, SourceState, LOCAL_INTERNAL_SOURCE_ID,
};

const PLUGIN_NAME: &str = "org.evoframework.playback.mpd";

/// Wire-payload version for the `audio.library.v1` shelf.
pub(crate) const LIBRARY_PAYLOAD_VERSION: u32 = 1;

const SUBJECT_TYPE_SOURCES: &str = "audio_library_sources";
const SUBJECT_TYPE_STATE: &str = "audio_library_state";
const SUBJECT_TYPE_SCAN_PROGRESS: &str = "audio_library_scan_progress";

const SCHEME_LIBRARY: &str = "evo.audio.library";

const VALUE_SOURCES: &str = "sources";
const VALUE_STATE: &str = "state";
const VALUE_SCAN_PROGRESS: &str = "scan_progress";

/// Probe budget for synchronous probe / wake verbs (per the
/// catalogue's bounded-time intent for operator gestures).
const PROBE_BUDGET_MS: u64 = 3_000;

/// Default search-results cap. Operator-issued queries above
/// this are clamped silently.
pub(crate) const SEARCH_MAX_RESULTS_CAP: u32 = 1000;

// ----- shared context -----

#[derive(Clone)]
pub(crate) struct LibraryContext {
    /// MPD's music_directory.
    pub(crate) music_directory: PathBuf,
    /// Shared source registry.
    pub(crate) registry: SourceRegistry,
    /// Subject announcer.
    pub(crate) subjects: Arc<dyn SubjectAnnouncer>,
    /// In-memory browse cache keyed by `(source_id, relative_path)`.
    browse_cache: Arc<Mutex<HashMap<(String, String), CachedBrowse>>>,
    /// Mirror of last published audio_library_sources envelope.
    sources_mirror: Arc<Mutex<Option<serde_json::Value>>>,
    /// Mirror of last published audio_library_state envelope.
    state_mirror: Arc<Mutex<Option<serde_json::Value>>>,
    /// Works aggregate cache. Populated by
    /// [`recompute_works_aggregate`] on warm-start + on every
    /// `Database` / `Update` idle event. `library.list_works`
    /// and `library.get_work_recordings` read from this cache;
    /// the library_state envelope reads the embedded
    /// ClassicalCounters. `None` until the first scan completes
    /// — the wire reports the counters as JSON null per the
    /// truth-or-null invariant.
    pub(crate) works_aggregate:
        Arc<Mutex<Option<crate::works::WorksAggregate>>>,
    /// Peer-shelf dispatcher. Populated from
    /// [`evo_plugin_sdk::contract::LoadContext::shelf_request_dispatcher`]
    /// at plugin admission (both in-process and OOP wire paths).
    /// `library.browse_library` uses this to dispatch to
    /// `source.dlna.browse` on the `audio.dlna` shelf for
    /// `NetworkDlna` sources rather than reaching into UPnP SOAP
    /// in-process — that keeps DLNA IO owned by the plugin whose
    /// manifest declares it and eliminates the MPD-music_directory
    /// error surface for network sources.
    pub(crate) shelf_dispatcher: Option<Arc<dyn ShelfRequestDispatcher>>,
    /// Tracks the operator has forgotten. Every answer that lists
    /// tracks — browse, search, the facet drills, the two
    /// play-history reads — omits them. See
    /// [`crate::forgotten_tracks`].
    pub(crate) forgotten: crate::forgotten_tracks::ForgottenTracks,
    /// What each online DLNA source holds, for search. See
    /// [`crate::dlna_index`].
    pub(crate) dlna_index: crate::dlna_index::DlnaIndex,
    /// When an index may start, and with which MPD handles. See
    /// [`crate::scan_door`].
    pub(crate) scan_gate: crate::scan_door::ScanGate,
    /// Scan-time local artwork hashes carried on list rows as
    /// `artwork_hash`. See [`crate::artwork_hash`].
    pub(crate) artwork_hashes: crate::artwork_hash::ArtworkHashIndex,
}

impl LibraryContext {
    pub(crate) fn new(
        music_directory: PathBuf,
        registry: SourceRegistry,
        subjects: Arc<dyn SubjectAnnouncer>,
        shelf_dispatcher: Option<Arc<dyn ShelfRequestDispatcher>>,
    ) -> Self {
        Self {
            music_directory,
            registry,
            subjects,
            browse_cache: Arc::new(Mutex::new(HashMap::new())),
            sources_mirror: Arc::new(Mutex::new(None)),
            state_mirror: Arc::new(Mutex::new(None)),
            works_aggregate: Arc::new(Mutex::new(None)),
            shelf_dispatcher,
            forgotten: crate::forgotten_tracks::ForgottenTracks::default(),
            dlna_index: crate::dlna_index::DlnaIndex::default(),
            scan_gate: crate::scan_door::ScanGate::settled(),
            artwork_hashes: Default::default(),
        }
    }

    /// Share the scan-time artwork hash index. Without this the
    /// context carries an empty one and no row has `artwork_hash`.
    pub(crate) fn with_artwork_hashes(
        mut self,
        index: crate::artwork_hash::ArtworkHashIndex,
    ) -> Self {
        self.artwork_hashes = index;
        self
    }

    /// Keep the forgotten set here. Without this the context
    /// forgets nothing across a restart.
    pub(crate) fn with_forgotten(
        mut self,
        forgotten: crate::forgotten_tracks::ForgottenTracks,
    ) -> Self {
        self.forgotten = forgotten;
        self
    }

    /// Keep the DLNA search index here. Without this the context
    /// indexes nothing across a restart.
    pub(crate) fn with_dlna_index(
        mut self,
        index: crate::dlna_index::DlnaIndex,
    ) -> Self {
        self.dlna_index = index;
        self
    }

    /// Kick indexes through `gate`. Without this the context's
    /// gate is open and holds no MPD handles, so `add_source` and
    /// the restart pass start nothing.
    pub(crate) fn with_scan_gate(
        mut self,
        gate: crate::scan_door::ScanGate,
    ) -> Self {
        self.scan_gate = gate;
        self
    }
}

/// One cached browse listing. Keyed by `(source_id, path)`.
/// `fetched_at_ms` is the wall-clock at which the cache was
/// populated; subscribers display "fetched 5 minutes ago"
/// stale-cache hints in the UI.
#[allow(dead_code)]
#[derive(Clone)]
struct CachedBrowse {
    entries: Vec<serde_json::Value>,
    fetched_at_ms: u64,
}

// ----- subject emitters -----

pub(crate) async fn announce_subjects(ctx: &LibraryContext) {
    announce_sources(ctx).await;
    announce_state(ctx).await;
    announce_scan_progress(ctx).await;
}

async fn announce_sources(ctx: &LibraryContext) {
    let addressing = ExternalAddressing::new(SCHEME_LIBRARY, VALUE_SOURCES);
    let env = render_sources_envelope(ctx).await;
    {
        let mut g = ctx.sources_mirror.lock().await;
        *g = Some(env.clone());
    }
    let announcement =
        SubjectAnnouncement::new(SUBJECT_TYPE_SOURCES, vec![addressing])
            .with_state(env);
    if let Err(e) = ctx.subjects.announce(announcement).await {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "audio_library_sources subject announce failed"
        );
    }
}

async fn announce_state(ctx: &LibraryContext) {
    let addressing = ExternalAddressing::new(SCHEME_LIBRARY, VALUE_STATE);
    let env = render_state_envelope(ctx).await;
    {
        let mut g = ctx.state_mirror.lock().await;
        *g = Some(env.clone());
    }
    let announcement =
        SubjectAnnouncement::new(SUBJECT_TYPE_STATE, vec![addressing])
            .with_state(env);
    if let Err(e) = ctx.subjects.announce(announcement).await {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "audio_library_state subject announce failed"
        );
    }
}

async fn announce_scan_progress(ctx: &LibraryContext) {
    let addressing =
        ExternalAddressing::new(SCHEME_LIBRARY, VALUE_SCAN_PROGRESS);
    let env = json!({
        "v":     LIBRARY_PAYLOAD_VERSION,
        "scans": Vec::<serde_json::Value>::new(),
    });
    let announcement =
        SubjectAnnouncement::new(SUBJECT_TYPE_SCAN_PROGRESS, vec![addressing])
            .with_state(env);
    if let Err(e) = ctx.subjects.announce(announcement).await {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "audio_library_scan_progress subject announce failed"
        );
    }
}

/// Refresh both sources + state subjects from the registry's
/// current snapshot. Called on every registry mutation
/// (add/remove/transition) + on operator probe/wake/update
/// gestures.
pub(crate) async fn publish_subjects(ctx: &LibraryContext) {
    let sources_env = render_sources_envelope(ctx).await;
    let state_env = render_state_envelope(ctx).await;
    {
        let mut g = ctx.sources_mirror.lock().await;
        *g = Some(sources_env.clone());
    }
    {
        let mut g = ctx.state_mirror.lock().await;
        *g = Some(state_env.clone());
    }
    let sources_addr = ExternalAddressing::new(SCHEME_LIBRARY, VALUE_SOURCES);
    if let Err(e) = ctx.subjects.update_state(sources_addr, sources_env).await {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "audio_library_sources update_state failed"
        );
    }
    let state_addr = ExternalAddressing::new(SCHEME_LIBRARY, VALUE_STATE);
    if let Err(e) = ctx.subjects.update_state(state_addr, state_env).await {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "audio_library_state update_state failed"
        );
    }
}

async fn render_sources_envelope(ctx: &LibraryContext) -> serde_json::Value {
    let snapshot = ctx.registry.snapshot().await;
    let sources: Vec<serde_json::Value> =
        snapshot.iter().map(render_source_row).collect();
    json!({
        "v":       LIBRARY_PAYLOAD_VERSION,
        "sources": sources,
        "total":   snapshot.len(),
    })
}

/// Serialise one [`SourceRecord`] for the `audio_library_sources`
/// wire envelope. Splits by kind so filesystem-derived fields
/// (`mount_path`, `track_count`, `track_count_available`, `last_
/// scan_at_ms`, `mpd_storage_name`) are omitted for `NetworkDlna`
/// sources — a UPnP MediaServer is neither mounted at a path nor
/// scanned track-by-track, and emitting those fields with
/// synthesised or zero values leaks local-library semantics into
/// an operator-facing surface that has none.
fn render_source_row(record: &SourceRecord) -> serde_json::Value {
    let mut row = json!({
        "id":                    record.id,
        "display_name":          record.display_name,
        "kind":                  record.kind,
        "state":                 record.state,
        "probe_cadence_ms":      record.probe_cadence_ms,
        "scan_policy":           record.scan_policy,
        "last_seen_online_at_ms": record.last_seen_online_at_ms,
    });
    if !matches!(record.kind, SourceKind::NetworkDlna { .. }) {
        if let Some(obj) = row.as_object_mut() {
            obj.insert(
                "mount_path".into(),
                json!(record.mount_path.to_string_lossy()),
            );
            obj.insert("track_count".into(), json!(record.track_count));
            obj.insert(
                "track_count_available".into(),
                json!(record.track_count_available),
            );
            obj.insert("last_scan_at_ms".into(), json!(record.last_scan_at_ms));
            if let Some(alias) = &record.mpd_storage_name {
                obj.insert("mpd_storage_name".into(), json!(alias));
            }
        }
    }
    if let Some(obj) = row.as_object_mut() {
        obj.retain(|_, v| !v.is_null());
    }
    row
}

async fn render_state_envelope(ctx: &LibraryContext) -> serde_json::Value {
    let snapshot = ctx.registry.snapshot().await;
    let total: u32 = snapshot.iter().map(|r| r.track_count).sum();
    let available: u32 = snapshot.iter().map(|r| r.track_count_available).sum();
    let last_full_scan: Option<u64> =
        snapshot.iter().filter_map(|r| r.last_scan_at_ms).max();
    // Classical counters from the works aggregate cache.
    // `None` until the first scan completes — projected as
    // JSON `null` per the truth-or-null invariant; the wire
    // never carries a fabricated 0 for "not yet computed".
    let counters = {
        let g = ctx.works_aggregate.lock().await;
        g.as_ref().map(|w| w.counters.clone()).unwrap_or_default()
    };
    json!({
        "v":                                  LIBRARY_PAYLOAD_VERSION,
        "total_tracks":                       total,
        "total_tracks_available":             available,
        "last_full_scan_at_ms":               last_full_scan,
        "active_scans":                       Vec::<String>::new(),
        "total_tracks_with_composer":         counters.total_tracks_with_composer,
        "distinct_works":                     counters.distinct_works,
        "works_with_multiple_recordings":     counters.works_with_multiple_recordings,
    })
}

// ----- verb payloads -----

#[derive(Debug, Deserialize)]
pub(crate) struct AddSourcePayload {
    pub(crate) v: u32,
    pub(crate) display_name: String,
    pub(crate) kind: SourceKind,
    pub(crate) mount_path: PathBuf,
    #[serde(default)]
    pub(crate) scan_policy: Option<ScanPolicy>,
    #[serde(default)]
    pub(crate) probe_cadence_ms: Option<u32>,
    /// Required when registering a cloud source with
    /// `eager_incremental` scan policy. Refuses without the
    /// operator-confirmed opt-in per the catalogue invariant
    /// `cloud-default-scan-policy-is-lazy`.
    #[serde(default)]
    pub(crate) cloud_eager_scan_acknowledged: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RemoveSourcePayload {
    pub(crate) v: u32,
    pub(crate) source_id: String,
    #[serde(default)]
    pub(crate) scrub_mpd_entries: bool,
    /// The caller is stopping consumers, not removing the source.
    ///
    /// `storage.usb`'s rename and repair both drop the library
    /// source so MPD lets go of the tree, then remount it under a
    /// new id or run fsck against it. They are not Remove: the
    /// volume must still be there afterwards.
    ///
    /// Rename also sets [`Self::scrub_mpd_entries`]: the old
    /// mount name is already gone from the filesystem, and the
    /// floor must lose those rows or the next name's rescan
    /// stacks on them. Repair leaves scrub off — the same path
    /// comes back.
    ///
    /// Defaults to false, so the operator's Remove — which the
    /// shell sends as `source_id` alone — is unchanged and still
    /// hands a USB source to `storage.usb.safe_remove`.
    #[serde(default)]
    pub(crate) consumer_stop: bool,
}

/// `library.rewrite_uri_prefix` — USB rename after remount.
///
/// Queue rows still hold `USB/<old>/…`. This rewrites them in
/// place onto `USB/<new>/…`. It is not Remove: the queue is
/// never cleared.
#[derive(Debug, Deserialize)]
pub(crate) struct RewriteUriPrefixPayload {
    pub(crate) v: u32,
    pub(crate) from_prefix: String,
    pub(crate) to_prefix: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct RewriteUriPrefixResponse {
    pub(crate) v: u32,
    pub(crate) rewritten: u32,
}

/// `library.park_uri_prefix` — take queue rows under a USB
/// leaf off MPD so rename can umount. Playing or not, those
/// rows are open files.
#[derive(Debug, Deserialize)]
pub(crate) struct ParkUriPrefixPayload {
    pub(crate) v: u32,
    pub(crate) prefix: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct ParkUriPrefixResponse {
    pub(crate) v: u32,
    pub(crate) items: Vec<crate::queue::ParkedQueueItem>,
    pub(crate) playing: bool,
    pub(crate) paused: bool,
    pub(crate) current: Option<u32>,
}

/// `library.restore_parked_uris` — put the parked rows back.
#[derive(Debug, Deserialize)]
pub(crate) struct RestoreParkedUrisPayload {
    pub(crate) v: u32,
    pub(crate) items: Vec<crate::queue::ParkedQueueItem>,
    #[serde(default)]
    pub(crate) playing: bool,
    #[serde(default)]
    pub(crate) paused: bool,
    #[serde(default)]
    pub(crate) current: Option<u32>,
    /// MPD `update` this path before `addid` so a remount's
    /// new leaf is in the database. Absent on the umount-fail
    /// put-back (files are still at the old path).
    #[serde(default)]
    pub(crate) update_prefix: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct RestoreParkedUrisResponse {
    pub(crate) v: u32,
    pub(crate) restored: u32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProbeSourcePayload {
    pub(crate) v: u32,
    pub(crate) source_id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WakeSourcePayload {
    pub(crate) v: u32,
    pub(crate) source_id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UpdateSourcePayload {
    pub(crate) v: u32,
    pub(crate) source_id: String,
    #[serde(default)]
    pub(crate) force_rescan: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BrowseLibraryPayload {
    pub(crate) v: u32,
    pub(crate) source_id: String,
    #[serde(default)]
    pub(crate) path: Option<String>,
    /// Zero-indexed page. Callers that omit `page` and
    /// `page_size` receive the first
    /// [`BROWSE_HARD_CAP`]-truncated slice — the honest
    /// large-library default (envelope carries `truncated:
    /// true` so operators know more is available).
    #[serde(default)]
    pub(crate) page: Option<usize>,
    /// Page size in entries. Bounded by [`BROWSE_HARD_CAP`]
    /// server-side; requesting more is silently clamped
    /// down (with `truncated: true` on the envelope). When
    /// absent the endpoint returns up to
    /// [`BROWSE_HARD_CAP`] entries.
    #[serde(default)]
    pub(crate) page_size: Option<usize>,
}

/// Server-side hard cap on a single browse response's entry
/// count. Aligns library browse with the queue's cap-500
/// pattern but at a higher default (4x) — 2000 entries is
/// enough to render one screen of a large-library scroll
/// window without paginating, but small enough that a rogue
/// caller cannot demand a 100k-entry response.
///
/// Callers who need more supply `page_size` explicitly
/// (still capped) plus `page` for successive slices; the
/// response envelope carries `truncated: true` +
/// `next_page` when there is more.
pub(crate) const BROWSE_HARD_CAP: usize = 2_000;

#[derive(Debug, Deserialize)]
pub(crate) struct SearchLibraryPayload {
    pub(crate) v: u32,
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) source_ids: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) include_offline: bool,
    #[serde(default = "default_search_max_results")]
    pub(crate) max_results: u32,
}

fn default_search_max_results() -> u32 {
    SEARCH_MAX_RESULTS_CAP
}

// ----- responses -----

#[derive(Debug, Serialize)]
pub(crate) struct AddSourceResponse {
    pub(crate) v: u32,
    pub(crate) source_id: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct ProbeSourceResponse {
    pub(crate) v: u32,
    pub(crate) source_id: String,
    pub(crate) state: SourceState,
    pub(crate) probed_at_ms: u64,
    pub(crate) probe_duration_ms: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct WakeSourceResponse {
    pub(crate) v: u32,
    pub(crate) source_id: String,
    pub(crate) woke: bool,
    pub(crate) state: SourceState,
}

#[derive(Debug, Serialize)]
pub(crate) struct UpdateSourceResponse {
    pub(crate) v: u32,
    pub(crate) source_id: String,
    pub(crate) scan_started: bool,
}

// ----- error type -----

#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum VerbError {
    #[error("{verb}: payload version {got} unsupported; expected {expected}")]
    PayloadVersion {
        verb: String,
        got: u32,
        expected: u32,
    },
    #[error("source id {source_id:?} not registered")]
    UnknownSource { source_id: String },
    #[error(
        "local-internal source is non-removable per audio.library.v1 invariant"
    )]
    NonRemovableLocalInternal,
    #[error("cloud source registered with eager_incremental scan policy requires cloud_eager_scan_acknowledged:true (refuses the eager-scan-on-cloud anti-pattern)")]
    CloudEagerScanRequiresAcknowledgement,
    #[error("source id {source_id:?} is currently Offline; wake it first")]
    SourceOffline { source_id: String },
    #[error("library.{verb}: MPD error: {reason}")]
    Mpd { verb: String, reason: String },
    #[error("library.add_source: source registration failed: {reason}")]
    Register { reason: String },
    /// A `local_usb` source whose claim the host does not bear out.
    #[error("{reason}")]
    UsbClaimInvalid { reason: String },
    #[error(
        "library.browse_library: source {source_id:?} mount_path {mount_path:?} \
         is not under MPD's music_directory {music_directory:?}; \
         browse over MPD requires the source to be mounted under MPD's library tree"
    )]
    SourceOutsideMusicDirectory {
        source_id: String,
        mount_path: String,
        music_directory: String,
    },
    #[error("library.get_work_recordings: work aggregate not yet computed; try again after the next Database / Update event")]
    WorkAggregateNotReady,
    #[error("library.get_work_recordings: work_id {work_id:?} not found in the current aggregate")]
    UnknownWork { work_id: String },
    #[error(
        "library.rewrite_uri_prefix: from_prefix and to_prefix must be \
         non-empty MPD folder paths"
    )]
    RewritePrefixInvalid,
    #[error(
        "library.rewrite_uri_prefix: from_prefix and to_prefix must differ"
    )]
    RewritePrefixUnchanged,
    #[error(
        "library.park_uri_prefix: prefix must be a non-empty MPD folder path"
    )]
    ParkPrefixInvalid,
    #[error("library.forget_track: uri must not be empty")]
    ForgetUriEmpty,
    #[error("library.forget_album: album must not be empty")]
    ForgetAlbumEmpty,
    #[error("library.forget_album: album {album:?} resolves to no track")]
    ForgetAlbumUnknown { album: String },
    /// A verb this one handed work to was refused by the steward, by
    /// name: `household_policy_locked` when the household protects
    /// it. Carried out under the same name, so the operator meets
    /// the refusal they would have met asking directly.
    #[error("library.{verb}: refused ({subclass}): {reason}")]
    Refused {
        verb: String,
        subclass: String,
        reason: String,
    },
}

fn check_version(v: u32, verb: &str) -> Result<(), VerbError> {
    if v != LIBRARY_PAYLOAD_VERSION {
        return Err(VerbError::PayloadVersion {
            verb: verb.to_string(),
            got: v,
            expected: LIBRARY_PAYLOAD_VERSION,
        });
    }
    Ok(())
}

fn is_cloud(kind: &SourceKind) -> bool {
    matches!(
        kind,
        SourceKind::CloudGdrive { .. } | SourceKind::CloudOnedrive { .. }
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Shelf name occupied by `org.evoframework.source.dlna`.
const AUDIO_DLNA_SHELF: &str = "audio.dlna";
/// Verb the DLNA source plugin exports for paged ContentDirectory
/// browse. The wire shape is `{v, service_id, object_id, page?,
/// page_size?}` and the response envelope carries
/// `{v, status, service_id, path, entries, page, page_size, total,
///  truncated, next_page}` where each entry carries a
/// ContentDirectory-native shape (`kind`, `name`, `path` = objectId,
/// plus `uri` = stream URL for items). Kept as a constant so a
/// future verb-name change surfaces at compile time on this caller.
const SOURCE_DLNA_BROWSE_VERB: &str = "source.dlna.browse";

/// Dispatch `library.browse_library` for a `NetworkDlna` source
/// through the framework's peer-shelf dispatcher onto
/// `source.dlna.browse`. Retires the in-process UPnP SOAP path that
/// used to run inside `playback.mpd` — DLNA IO now lives entirely
/// with the plugin whose manifest declares the `dlna:` URI scheme,
/// eliminating both the ownership violation and the MPD-`music_
/// directory` error surface that leaked "source is not under
/// music_directory" for network browses.
pub(crate) async fn browse_dlna_via_source_dlna(
    dispatcher: &Arc<dyn ShelfRequestDispatcher>,
    source_id: &str,
    service_id: &str,
    path: &str,
    page: usize,
    page_size: usize,
    source_state: &SourceState,
) -> Result<serde_json::Value, VerbError> {
    // DLNA hard cap is 100 — distinct from local BROWSE_HARD_CAP.
    let page_size = (page_size as u32).clamp(1, evo_dlna::DLNA_PAGE_HARD_CAP);
    let page_u32 = page as u32;
    let object_id = if path.is_empty() { "0" } else { path };
    let request = json!({
        "v": 1,
        "service_id": service_id,
        "object_id": object_id,
        "page": page_u32,
        "page_size": page_size,
    });
    let request_bytes =
        serde_json::to_vec(&request).map_err(|e| VerbError::Mpd {
            verb: "browse_library".into(),
            reason: format!("dlna browse: serialise request: {e}"),
        })?;
    let response_bytes = dispatcher
        .dispatch(
            AUDIO_DLNA_SHELF,
            SOURCE_DLNA_BROWSE_VERB,
            request_bytes,
            None,
        )
        .await
        .map_err(|e| VerbError::Mpd {
            verb: "browse_library".into(),
            reason: format!("dlna browse: {}", shelf_error_reason(&e)),
        })?;
    let response: serde_json::Value = serde_json::from_slice(&response_bytes)
        .map_err(|e| VerbError::Mpd {
        verb: "browse_library".into(),
        reason: format!("dlna browse: parse response: {e}"),
    })?;

    let native_entries = response
        .get("entries")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let entries: Vec<serde_json::Value> = native_entries
        .iter()
        .map(|e| render_dlna_browse_entry(e, service_id))
        .collect();
    let page_out = response
        .get("page")
        .and_then(|v| v.as_u64())
        .unwrap_or(page_u32 as u64);
    let page_size_out = response
        .get("page_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(page_size as u64);
    let total = response.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
    let truncated = response
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let next_page = response.get("next_page").cloned();

    Ok(json!({
        "v":            LIBRARY_PAYLOAD_VERSION,
        "source_id":    source_id,
        "path":         object_id,
        "entries":      entries,
        "stale":        false,
        "source_state": source_state,
        "page":         page_out,
        "page_size":    page_size_out,
        "total":        total,
        "truncated":    truncated,
        "next_page":    next_page,
        "service_id":   service_id,
    }))
}

/// Map a [`ShelfDispatchError`] onto an operator-readable one-line
/// reason. Preserves the classification word so downstream telemetry
/// / audit correlates on the same shape the wire-op layer emits.
fn shelf_error_reason(e: &ShelfDispatchError) -> String {
    match e {
        ShelfDispatchError::NoPluginOnShelf { shelf } => {
            format!("no plugin on shelf {shelf:?}")
        }
        ShelfDispatchError::VerbNotStockedOnShelf {
            shelf,
            request_type,
        } => {
            format!("verb {request_type:?} not stocked on shelf {shelf:?}")
        }
        ShelfDispatchError::Permanent { detail } => {
            format!("permanent: {detail}")
        }
        ShelfDispatchError::Transient { detail } => {
            format!("transient: {detail}")
        }
        ShelfDispatchError::DeadlineExceeded { budget_ms } => {
            format!("deadline exceeded ({budget_ms}ms)")
        }
        ShelfDispatchError::SubstrateFailure { detail } => {
            format!("substrate failure: {detail}")
        }
        ShelfDispatchError::Refused { subclass, detail } => {
            format!("refused ({subclass}): {detail}")
        }
        // A category this SDK does not name yet: its own message.
        other => other.to_string(),
    }
}

/// Translate one `source.dlna.browse` entry into the
/// `library.browse_library` entry shape.
///
/// Container entries carry the ContentDirectory objectId as
/// the browse `uri` so the UI drills into the container via
/// `library.browse_library` with `path = uri` (the same
/// contract local-folder browses use).
///
/// Item entries carry the stable identity
/// `dlna:<service_id>/<objectId>` as `uri` — the ONLY URI form
/// the operator glass sees or stores for a DLNA item. The
/// concrete `http(s)` stream url is an internal resolve detail
/// (the queue's [`resolve_uri_for_mpd`] boundary consults
/// `source.dlna.resolve` at MPD-add time) and never crosses
/// the browse surface. `source.dlna.browse` already emits the
/// stable form as its own entry `uri`; this mapping is a
/// pass-through with a defensive fall-back to a compose from
/// the entry's `path` + the response's `service_id` when a
/// legacy caller returns the raw stream.
fn render_dlna_browse_entry(
    entry: &serde_json::Value,
    service_id: &str,
) -> serde_json::Value {
    let kind = entry.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let object_id = entry.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let source_uri = entry.get("uri").and_then(|v| v.as_str()).unwrap_or("");
    // Prefer source.dlna's own emitted `uri` when it already
    // carries the `dlna:` stable scheme. If a legacy
    // source.dlna build emits an `http(s)` stream URL,
    // defensively compose the stable identity from
    // `service_id + object_id` so the browse wire never
    // surfaces `http(s)` on a file entry.
    let stable_uri = if source_uri.starts_with("dlna:") {
        source_uri.to_string()
    } else {
        format!("dlna:{service_id}/{object_id}")
    };
    match kind {
        "directory" => json!({
            "kind": "directory",
            "name": name,
            "uri":  object_id,
        }),
        _ => {
            let mut out = json!({
                "kind":        "file",
                "name":        name,
                "title":       entry.get("title").cloned(),
                "artist":      entry.get("artist").cloned(),
                "album":       entry.get("album").cloned(),
                "genre":       entry.get("genre").cloned(),
                "date":        entry.get("date").cloned(),
                "composer":    entry.get("composer").cloned(),
                "artwork_url": entry.get("artwork_url").cloned(),
                "uri":         stable_uri,
            });
            if let Some(obj) = out.as_object_mut() {
                obj.retain(|_, v| !v.is_null());
            }
            out
        }
    }
}

/// Upsert `NetworkDlna` sources from the source.dlna discovered sidecar.
pub(crate) async fn sync_dlna_discovered(ctx: &LibraryContext) {
    let path = evo_dlna::default_discovered_path();
    let file = match evo_dlna::read_discovered(&path) {
        Ok(f) => f,
        Err(e) => {
            tracing::debug!(
                plugin = PLUGIN_NAME,
                error = %e,
                "library: dlna discovered sidecar unreadable"
            );
            return;
        }
    };
    let existing = ctx.registry.snapshot().await;
    let mut changed = false;
    for server in file.servers {
        let kind = SourceKind::NetworkDlna {
            service_id: server.service_id.clone(),
            control_url: server.control_url.clone(),
            base_url: server.base_url.clone(),
        };
        if let Some(rec) = existing.iter().find(|r| {
            matches!(
                &r.kind,
                SourceKind::NetworkDlna { service_id, .. }
                    if service_id == &server.service_id
            )
        }) {
            let needs_update =
                rec.display_name != server.friendly_name || rec.kind != kind;
            if needs_update {
                let mut updated = rec.clone();
                updated.display_name = server.friendly_name.clone();
                updated.kind = kind;
                ctx.registry.upsert(updated).await;
                changed = true;
            }
            continue;
        }
        let id = format!("dlna-{}", sanitise_id(&server.service_id));
        let mount = std::path::PathBuf::from(format!(
            "/var/lib/evo/dlna/{}",
            server.service_id
        ));
        let record = SourceRecord {
            id,
            display_name: server.friendly_name.clone(),
            kind: kind.clone(),
            mount_path: mount,
            mpd_storage_name: None,
            state: SourceState::Probing,
            last_seen_online_at_ms: None,
            probe_cadence_ms: default_probe_cadence_for(&kind),
            scan_policy: ScanPolicy::BrowseOnly,
            track_count: 0,
            track_count_available: 0,
            last_scan_at_ms: None,
        };
        ctx.registry.upsert(record).await;
        changed = true;
    }
    if changed {
        let _ = ctx.registry.persist().await;
        publish_subjects(ctx).await;
    }
}

/// Handle for the DLNA discovery-sync + probe background task.
pub(crate) struct DlnaSyncHandle {
    task: tokio::task::JoinHandle<()>,
    shutdown: Arc<tokio::sync::Notify>,
}

impl DlnaSyncHandle {
    /// Signal shutdown + await task completion.
    pub(crate) async fn stop(self) {
        self.shutdown.notify_one();
        let _ = self.task.await;
    }
}

/// Cadence for reading `discovered.json` and re-probing
/// `NetworkDlna` sources. Source.dlna writes the sidecar on a
/// ~60s discover loop; syncing twice per discovery period keeps
/// the library subject within one probe of a new server.
const DLNA_SYNC_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(30);

/// Spawn the background task that upserts discovered DLNA
/// servers into the source registry and probes their
/// ContentDirectory reachability.
pub(crate) fn spawn_dlna_sync(ctx: LibraryContext) -> DlnaSyncHandle {
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let task_shutdown = Arc::clone(&shutdown);
    let task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(DLNA_SYNC_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = task_shutdown.notified() => break,
                _ = ticker.tick() => {
                    sync_dlna_discovered(&ctx).await;
                    let snapshot = ctx.registry.snapshot().await;
                    for record in snapshot {
                        if !matches!(
                            record.kind,
                            SourceKind::NetworkDlna { .. }
                        ) {
                            continue;
                        }
                        let budget = std::time::Duration::from_millis(3_000);
                        let outcome =
                            probe_source(&record, budget).await;
                        if let Err(e) = ctx
                            .registry
                            .transition(&record.id, outcome.new_state)
                            .await
                        {
                            tracing::debug!(
                                plugin = PLUGIN_NAME,
                                source_id = %record.id,
                                error = %e,
                                "dlna sync: probe transition failed"
                            );
                        }
                    }
                    publish_subjects(&ctx).await;
                }
            }
        }
    });
    DlnaSyncHandle { task, shutdown }
}

// ----- verb handlers -----

pub(crate) async fn handle_list_sources(
    ctx: &LibraryContext,
) -> serde_json::Value {
    let g = ctx.sources_mirror.lock().await;
    g.clone().unwrap_or_else(|| {
        json!({
            "v":       LIBRARY_PAYLOAD_VERSION,
            "sources": Vec::<serde_json::Value>::new(),
            "total":   0,
        })
    })
}

/// Ask the household door whether the consumer being served may
/// change sources now. Fails closed: a door that cannot be asked
/// is not an open one.
async fn require_household_door(
    ctx: &LibraryContext,
    verb: &'static str,
) -> Result<(), VerbError> {
    let Some(dispatcher) = ctx.shelf_dispatcher.as_ref() else {
        return Err(VerbError::Mpd {
            verb: verb.to_string(),
            reason: "the household door cannot be asked: no peer dispatcher \
                     at admission"
                .to_string(),
        });
    };
    let body = serde_json::to_vec(&json!({
        "scope": crate::household_door::SOURCES_SCOPE,
    }))
    .map_err(|e| VerbError::Mpd {
        verb: verb.to_string(),
        reason: e.to_string(),
    })?;
    dispatcher
        .dispatch(
            crate::household_door::HOUSEHOLD_SHELF,
            crate::household_door::HOUSEHOLD_REQUIRE,
            body,
            None,
        )
        .await
        .map(|_| ())
        .map_err(|e| match e {
            ShelfDispatchError::Refused { subclass, detail } => {
                VerbError::Refused {
                    verb: verb.to_string(),
                    subclass,
                    reason: detail,
                }
            }
            other => VerbError::Mpd {
                verb: verb.to_string(),
                reason: format!(
                    "the household door could not be asked: {other}"
                ),
            },
        })
}

/// `library.add_source` as a consumer reaches it. A source that is
/// not a USB volume is a share (or a media server), and adding one
/// is protected by the household door.
///
/// A USB source is not door-gated: `storage.usb` registers every
/// stick through this verb as it is plugged in, at any household
/// level. The request names no caller, so a stick is not trusted on
/// its say-so either. The claim is checked against the host: a
/// mount path that is not a mounted block device under the USB
/// root is refused and nothing is registered
/// ([`crate::usb_claim`]).
pub(crate) async fn add_source_for_consumer(
    ctx: &LibraryContext,
    payload: AddSourcePayload,
) -> Result<AddSourceResponse, VerbError> {
    add_source_checked(ctx, payload, &crate::usb_claim::SystemMounts).await
}

/// [`add_source_for_consumer`] against a given host.
pub(crate) async fn add_source_checked(
    ctx: &LibraryContext,
    payload: AddSourcePayload,
    host: &dyn crate::usb_claim::HostMounts,
) -> Result<AddSourceResponse, VerbError> {
    match &payload.kind {
        SourceKind::LocalUsb { device_node, .. } => {
            crate::usb_claim::verify_usb_claim(
                &ctx.music_directory,
                &payload.mount_path,
                device_node,
                host,
            )
            .map_err(|e| VerbError::UsbClaimInvalid {
                reason: e.to_string(),
            })?;
        }
        _ => require_household_door(ctx, "add_source").await?,
    }
    handle_add_source(ctx, payload).await
}

/// `library.remove_source` as a consumer reaches it. Gated for every
/// source that is not a USB volume, whatever flags the payload
/// carries: `consumer_stop` still drops the registry row, so it is
/// not a way round the door. A USB source keeps its own gate, the
/// nested `storage.usb.safe_remove`. An unknown id is not gated;
/// it changes nothing and answers `UnknownSource` as before.
pub(crate) async fn remove_source_for_consumer(
    ctx: &LibraryContext,
    queue: &crate::queue::QueueContext,
    conn: &mut MpdConnection,
    payload: RemoveSourcePayload,
) -> Result<(), VerbError> {
    let protected = match ctx.registry.get(&payload.source_id).await {
        Some(record) => !matches!(record.kind, SourceKind::LocalUsb { .. }),
        None => false,
    };
    if protected {
        require_household_door(ctx, "remove_source").await?;
    }
    handle_remove_source(ctx, queue, conn, payload).await
}

pub(crate) async fn handle_add_source(
    ctx: &LibraryContext,
    payload: AddSourcePayload,
) -> Result<AddSourceResponse, VerbError> {
    check_version(payload.v, "library.add_source")?;
    // Determine effective scan policy + probe cadence.
    let scan_policy = payload
        .scan_policy
        .clone()
        .unwrap_or_else(|| default_scan_policy_for(&payload.kind));
    let probe_cadence_ms = payload
        .probe_cadence_ms
        .unwrap_or_else(|| default_probe_cadence_for(&payload.kind));

    // Cloud source + eager_incremental requires explicit
    // operator acknowledgement.
    if is_cloud(&payload.kind)
        && matches!(scan_policy, ScanPolicy::EagerIncremental { .. })
        && payload.cloud_eager_scan_acknowledged != Some(true)
    {
        return Err(VerbError::CloudEagerScanRequiresAcknowledgement);
    }

    // Allocate a new id. We use a kebab-case derivation of the
    // display_name plus a short epoch-suffix to avoid
    // collisions; alternative is full UUID via the `uuid`
    // crate, but the kebab-case form is operator-readable in
    // logs.
    let id = sanitise_id(&payload.display_name);
    let id = format!("{id}-{}", now_ms() % 1_000_000);

    let record = SourceRecord {
        id: id.clone(),
        display_name: payload.display_name,
        kind: payload.kind,
        mount_path: payload.mount_path,
        mpd_storage_name: None,
        state: SourceState::Probing,
        last_seen_online_at_ms: None,
        probe_cadence_ms,
        scan_policy,
        track_count: 0,
        track_count_available: 0,
        last_scan_at_ms: None,
    };
    ctx.registry
        .register(record)
        .await
        .map_err(|e| VerbError::Register {
            reason: e.to_string(),
        })?;

    // Probe this one source now, the same way warm-start probes
    // every source at admission: same `probe_source`, same
    // budget, same `transition`.
    //
    // `register` inserts Probing and is deliberately silent, and
    // the other transition callers are load-only, DLNA-only, or
    // operator verbs. Without this a source added mid-session
    // would sit at Probing with no state change on the bus, so
    // the sticker + track-count writer would never wake for it
    // and the operator would read 0 of 0 until the next explicit
    // probe or a steward restart.
    //
    // Blocking, as `run_warm_start_probes_blocking` is: one
    // source, a bounded budget, and the response then carries a
    // state that was actually observed rather than a placeholder.
    let mut became_online = false;
    let mut local_usb = false;
    if let Some(registered) = ctx.registry.get(&id).await {
        let outcome = crate::source_registry::probe_source(
            &registered,
            crate::source_registry::PROBE_BUDGET,
        )
        .await;
        local_usb = matches!(registered.kind, SourceKind::LocalUsb { .. });
        let online = matches!(outcome.new_state, SourceState::Online);
        if let Err(e) = ctx.registry.transition(&id, outcome.new_state).await {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                source_id = %id,
                error = %e,
                "add_source: probe transition failed; source stays Probing \
                 until the next probe"
            );
        } else {
            became_online = online;
        }
    }

    let _ = ctx.registry.persist().await;
    publish_subjects(ctx).await;
    // The first index: the same door as the shares sync and the
    // restart pass. A USB store attached here was mounted, so its
    // `on_mount_event` counts too. The kick waits for the gate and
    // does not hold this verb.
    crate::scan_door::kick_after_add(
        ctx,
        &id,
        crate::scan_door::ScanTrigger::observed_now(
            became_online,
            became_online && local_usb,
        ),
    );
    Ok(AddSourceResponse {
        v: LIBRARY_PAYLOAD_VERSION,
        source_id: id,
    })
}

fn sanitise_id(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if matches!(ch, ' ' | '-' | '_') && !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "source".to_string()
    } else {
        trimmed
    }
}

pub(crate) async fn handle_remove_source(
    ctx: &LibraryContext,
    queue: &crate::queue::QueueContext,
    conn: &mut MpdConnection,
    payload: RemoveSourcePayload,
) -> Result<(), VerbError> {
    check_version(payload.v, "library.remove_source")?;
    if payload.source_id == LOCAL_INTERNAL_SOURCE_ID {
        return Err(VerbError::NonRemovableLocalInternal);
    }
    let record =
        ctx.registry.get(&payload.source_id).await.ok_or_else(|| {
            VerbError::UnknownSource {
                source_id: payload.source_id.clone(),
            }
        })?;

    // A USB source's Remove is a detach, then this same call
    // drops the catalogue. USB must not dispatch this verb back:
    // playback.mpd is one OOP process, and a nested
    // library.remove_source never runs while this call is still
    // waiting for safe_remove. Field 17:27:51 umount+eject then
    // silence, glass stuck on retract, refresh Loading sources
    // forever — that is this wait.
    //
    // Three callers reach this verb with a USB source and they
    // are told apart by two flags, not one:
    //
    //   - the operator's Remove: neither flag, from the shell as
    //     `source_id` alone. Hands the volume to USB
    //     (`retract_library: false`), then falls through.
    //   - Sources-page safe_remove after detach: scrub set.
    //     Falls through. USB may call us; we do not call USB.
    //   - rename after umount: consumer_stop and scrub set. The
    //     old name's rows leave the floor; the volume remounts
    //     under a new id, so this is not a detach.
    //   - repair stopping consumers before fsck: consumer_stop
    //     set. Same path comes back; scrub stays off.
    let usb_handover = !payload.consumer_stop
        && !payload.scrub_mpd_entries
        && matches!(record.kind, SourceKind::LocalUsb { .. });
    let nas_remove = !payload.consumer_stop
        && matches!(
            record.kind,
            SourceKind::NetworkNasSmb { .. } | SourceKind::NetworkNasNfs { .. }
        );
    if usb_handover {
        // MPD holds every queued track under the stick's tree as
        // an open file, and an open file is what turns the clean
        // umount into EBUSY and then a lazy detach. The queue is
        // released here, before the volume is handed over, so the
        // detach that follows has nothing of ours to fight.
        release_queue_for_source(queue, ctx, conn, &record).await;
        // Stored playlists and favourites are not open files on
        // the mount, so they do not block umount. They still
        // hold the stick's tracks after the floor is scrubbed:
        // gone-curation retains an unresolved USB leftover so a
        // rename does not empty the list. Remove is not rename.
        release_stored_playlists_for_source(ctx, conn, &record).await;
        remove_usb_via_safe_remove(ctx, &payload.source_id, &record).await?;
    } else if nas_remove {
        // SMB and NFS Remove is the USB consumer door without
        // a volume handover: queue, stored playlists, and
        // favourites leave with the share. A later envelope
        // tick must not have been the thing that dropped them
        // in silence.
        release_queue_for_source(queue, ctx, conn, &record).await;
        release_stored_playlists_for_source(ctx, conn, &record).await;
    } else if payload.scrub_mpd_entries && !payload.consumer_stop {
        // Sources-page Remove already detached, then lands here
        // with scrub set. The queue was released on the first
        // door or was empty. The stored lists still hold the
        // stick. Rename sets consumer_stop and must not take
        // this branch — rewrite puts those URIs on the new name.
        release_stored_playlists_for_source(ctx, conn, &record).await;
    }

    // Optional MPD scrub: run `update PATH` after unmount so
    // MPD's database notices the songs are gone.
    //
    // The path is the source's mount expressed relative to
    // music_directory, the same basis browse and the enumerator
    // use. An absolute mount is a Bad URI to MPD, so the scrub
    // silently did nothing and the stick's tracks stayed in the
    // database — Local library > USB > Audio still listing a
    // volume that had been detached.
    let scrub = payload.scrub_mpd_entries || usb_handover || nas_remove;
    if scrub {
        match mpd_database_relative_path(
            &ctx.music_directory,
            &record.mount_path,
            "",
        ) {
            Ok(path) => {
                // Scrub the PARENT, not the source's own path.
                //
                // By the time this runs the source's directory is
                // usually gone: storage.usb has detached the
                // volume and network.shares deletes its empty
                // mount-root on remove. `update <path>` walks the
                // filesystem at that path, so pointing it at a
                // directory that no longer exists walks nothing
                // and MPD keeps every stale row beneath it —
                // Local library goes on listing a NAS the
                // operator removed, and its tracks stay
                // saveable into a playlist from that leftover
                // browse.
                //
                // Updating the parent makes MPD re-walk the level
                // the child vanished from, which is what actually
                // prunes the child. A source sitting directly at
                // the database root scrubs the whole root, which
                // is the same walk by another name.
                let scrub_at = scrub_parent_of(&path);
                let target = scrub_at.as_deref();
                if let Err(e) = conn.update(target).await {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        source_id = %payload.source_id,
                        mpd_base = %path,
                        scrub_at = ?scrub_at,
                        error = %e,
                        "library.remove_source: MPD scrub update failed; \
                         source removal still proceeds"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    source_id = %payload.source_id,
                    error = %e,
                    "library.remove_source: source is not under \
                     music_directory; MPD cannot address it, so there is \
                     nothing to scrub"
                );
            }
        }
    }
    ctx.registry.remove(&payload.source_id).await.map_err(|e| {
        VerbError::Register {
            reason: e.to_string(),
        }
    })?;
    // The floor source is mounted at `music_directory`, so its
    // `find base` is the database root and its count includes
    // every source underneath it. The scrub above just took a
    // stick's tracks out of that database; without re-counting,
    // the card would be gone while Local library still reported
    // the songs that went with it.
    // The scrub above only queued an update job. Wait for MPD to
    // finish pruning before re-counting, or the floor is written
    // from a database that still holds the removed rows.
    if scrub && wait_for_scrub_to_settle(conn).await {
        settle_local_internal_counts(ctx, conn).await;
    }
    let _ = ctx.registry.persist().await;
    publish_subjects(ctx).await;
    Ok(())
}

/// Rewrite leftover queue URIs after a volume remounts under a
/// new name.
///
/// USB rename umounts, scrubs the old leaf from the floor, then
/// remounts. The operator queue still holds `USB/<old>/…`.
/// `addid` of the new path needs those files in MPD's database,
/// so this waits for `update` of the new prefix to settle, then
/// rewrites in place. A failed `addid` leaves the old row —
/// never `clear`, never `stop`.
pub(crate) async fn handle_rewrite_uri_prefix(
    _ctx: &LibraryContext,
    queue: &crate::queue::QueueContext,
    conn: &mut MpdConnection,
    payload: RewriteUriPrefixPayload,
) -> Result<RewriteUriPrefixResponse, VerbError> {
    check_version(payload.v, "library.rewrite_uri_prefix")?;
    let from = payload.from_prefix.trim().trim_end_matches('/');
    let to = payload.to_prefix.trim().trim_end_matches('/');
    if from.is_empty()
        || to.is_empty()
        || !from.contains('/')
        || !to.contains('/')
        || from.contains("://")
        || to.contains("://")
    {
        return Err(VerbError::RewritePrefixInvalid);
    }
    if from == to {
        return Err(VerbError::RewritePrefixUnchanged);
    }
    if let Err(e) = conn.update(Some(to)).await {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            to_prefix = %to,
            error = %e,
            "library.rewrite_uri_prefix: update of the new name failed; \
             rewrite still tries so a scan that already landed is not lost"
        );
    } else {
        let _ = wait_for_update_to_settle(
            conn,
            REWRITE_SETTLE_DEADLINE,
            "rewrite_uri_prefix",
        )
        .await;
    }
    let rewritten =
        crate::queue::rewrite_queue_uris_under(queue, conn, from, to)
            .await
            .map_err(|e| VerbError::Mpd {
                verb: "rewrite_uri_prefix".into(),
                reason: e.to_string(),
            })?;
    if let Err(e) = crate::playlist::rewrite_stored_uris_under(
        conn,
        from,
        to,
        crate::playlist::DEFAULT_FAVOURITES_PLAYLIST_NAME,
    )
    .await
    {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            from_prefix = %from,
            to_prefix = %to,
            error = %e,
            "library.rewrite_uri_prefix: stored playlist rewrite failed; \
             queue rows already moved"
        );
    }
    Ok(RewriteUriPrefixResponse {
        v: LIBRARY_PAYLOAD_VERSION,
        rewritten: rewritten as u32,
    })
}

fn usb_folder_prefix(raw: &str) -> Option<&str> {
    let prefix = raw.trim().trim_end_matches('/');
    if prefix.is_empty() || !prefix.contains('/') || prefix.contains("://") {
        None
    } else {
        Some(prefix)
    }
}

/// Take queue rows under a USB leaf off MPD so the volume can
/// umount. Playing or stopped, those rows hold the tree open.
pub(crate) async fn handle_park_uri_prefix(
    queue: &crate::queue::QueueContext,
    conn: &mut MpdConnection,
    payload: ParkUriPrefixPayload,
) -> Result<ParkUriPrefixResponse, VerbError> {
    check_version(payload.v, "library.park_uri_prefix")?;
    let prefix = usb_folder_prefix(&payload.prefix)
        .ok_or(VerbError::ParkPrefixInvalid)?;
    let parked = crate::queue::park_queue_items_under(queue, conn, prefix)
        .await
        .map_err(|e| VerbError::Mpd {
            verb: "park_uri_prefix".into(),
            reason: e.to_string(),
        })?;
    Ok(ParkUriPrefixResponse {
        v: LIBRARY_PAYLOAD_VERSION,
        items: parked.items,
        playing: parked.playing,
        paused: parked.paused,
        current: parked.current,
    })
}

/// Put parked queue rows back after remount (new URIs) or
/// after a refused umount (same URIs).
pub(crate) async fn handle_restore_parked_uris(
    queue: &crate::queue::QueueContext,
    conn: &mut MpdConnection,
    payload: RestoreParkedUrisPayload,
) -> Result<RestoreParkedUrisResponse, VerbError> {
    check_version(payload.v, "library.restore_parked_uris")?;
    if let Some(raw) = payload.update_prefix.as_deref() {
        if let Some(prefix) = usb_folder_prefix(raw) {
            if let Err(e) = conn.update(Some(prefix)).await {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    prefix,
                    error = %e,
                    "library.restore_parked_uris: update of the new name \
                     failed; restore still tries"
                );
            } else {
                let _ = wait_for_update_to_settle(
                    conn,
                    REWRITE_SETTLE_DEADLINE,
                    "restore_parked_uris",
                )
                .await;
            }
        }
    }
    let parked = crate::queue::ParkedQueue {
        items: payload.items,
        playing: payload.playing,
        paused: payload.paused,
        current: payload.current,
    };
    let restored = crate::queue::restore_parked_queue(queue, conn, &parked)
        .await
        .map_err(|e| VerbError::Mpd {
            verb: "restore_parked_uris".into(),
            reason: e.to_string(),
        })?;
    Ok(RestoreParkedUrisResponse {
        v: LIBRARY_PAYLOAD_VERSION,
        restored: restored as u32,
    })
}

/// Mount roots owned by other plugins: their children are
/// source mount points, not library content.
///
/// `network.shares` mounts each share at `NAS/<alias>` and
/// `storage.usb` each volume at `USB/<stable-id>`. A directory
/// directly beneath one of these is a source or it is nothing.
const SOURCE_MOUNT_ROOTS: &[&str] = &["NAS", "USB"];

/// Whether the floor should list this database-relative
/// directory.
///
/// A mount point whose source is gone is a leftover directory,
/// not a library entry. Remove deletes the record and the rows,
/// but it cannot delete a mount-root directory a failed unmount
/// left on disk — and MPD lists what is on disk. So the floor
/// asks the registry, not the filesystem: a child of `NAS/` or
/// `USB/` is listed only while a source owns it, and the mount
/// root itself only while it still holds one. Anything outside
/// those roots is ordinary content and is always listed.
///
/// This is what keeps Local library from offering a NAS the
/// operator removed — and, because nothing can be browsed into
/// it, from letting a playlist be saved out of it afterwards.
pub(crate) fn floor_lists_directory(
    path: &str,
    music_directory: &std::path::Path,
    sources: &[SourceRecord],
) -> bool {
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    let Some(root) = segments.next() else {
        return true;
    };
    if !SOURCE_MOUNT_ROOTS.contains(&root) {
        return true;
    }
    let owned = |p: &std::path::Path| sources.iter().any(|s| s.mount_path == p);
    match segments.next() {
        // The mount root itself: keep it while it still holds a
        // source, so an emptied `NAS/` leaves the floor too.
        None => {
            let root_path = music_directory.join(root);
            sources.iter().any(|s| s.mount_path.starts_with(&root_path))
        }
        // A mount point: listed only while its source is live.
        Some(_) if path.split('/').filter(|s| !s.is_empty()).count() == 2 => {
            owned(&music_directory.join(path))
        }
        // Deeper than a mount point — inside a live source's own
        // tree, reachable only through it.
        Some(_) => true,
    }
}

/// The database-relative path whose re-walk prunes `path`.
///
/// `None` means the database root. A path with no separator
/// (`"NAS"`) sits at the root, so the root is what has to be
/// re-walked for MPD to notice it has gone.
pub(crate) fn scrub_parent_of(path: &str) -> Option<String> {
    match path.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => Some(parent.to_string()),
        _ => None,
    }
}

/// Release the operator queue of one source's tracks.
///
/// Best-effort throughout, and deliberately so: the operator
/// asked for the volume to come off. A queue that could not be
/// read is a dirtier detach — the wrapper escalates to a lazy
/// umount — but it is not a reason to refuse the gesture and
/// leave the stick stranded with nothing left to click. Same
/// posture as the MPD scrub in [`handle_remove_source`].
///
/// A source whose mount is not under `music_directory` has no
/// MPD-addressable prefix, so there is nothing of it in the
/// queue to release.
///
/// The release has to happen before the detach is asked for —
/// that is the whole point of it — so a detach that then
/// refuses (a busy volume whose holders are not us, a
/// system-live partition) leaves the operator with a queue that
/// has already lost those tracks and a volume still mounted.
/// The files are untouched and can be queued again; buying the
/// alternative would mean releasing after the umount, which is
/// exactly the ordering this exists to fix.
async fn release_queue_for_source(
    queue: &crate::queue::QueueContext,
    ctx: &LibraryContext,
    conn: &mut MpdConnection,
    record: &SourceRecord,
) {
    let prefix = match mpd_database_relative_path(
        &ctx.music_directory,
        &record.mount_path,
        "",
    ) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                source_id = %record.id,
                error = %e,
                "library.remove_source: source is not under \
                 music_directory; MPD cannot address it, so it has \
                 nothing in the queue to release"
            );
            return;
        }
    };
    match crate::queue::drop_queue_items_under(queue, conn, &prefix).await {
        Ok(0) => {}
        Ok(dropped) => tracing::info!(
            plugin = PLUGIN_NAME,
            source_id = %record.id,
            mpd_base = %prefix,
            dropped,
            "library.remove_source: released the queue of this \
             source's tracks before the detach"
        ),
        Err(e) => tracing::warn!(
            plugin = PLUGIN_NAME,
            source_id = %record.id,
            mpd_base = %prefix,
            error = %e,
            "library.remove_source: queue release failed; the detach \
             still proceeds and may escalate to a lazy umount"
        ),
    }
}

/// Drop stored-playlist and favourites rows under one source.
///
/// Best-effort: Remove still proceeds if a list cannot be
/// rewritten. Rename must not call this — it rewrites.
async fn release_stored_playlists_for_source(
    ctx: &LibraryContext,
    conn: &mut MpdConnection,
    record: &SourceRecord,
) {
    let prefix = match mpd_database_relative_path(
        &ctx.music_directory,
        &record.mount_path,
        "",
    ) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                source_id = %record.id,
                error = %e,
                "library.remove_source: source is not under \
                 music_directory; stored playlists have nothing of \
                 it to drop"
            );
            return;
        }
    };
    match crate::playlist::drop_stored_uris_under(
        conn,
        &prefix,
        crate::playlist::DEFAULT_FAVOURITES_PLAYLIST_NAME,
    )
    .await
    {
        Ok(0) => {}
        Ok(dropped) => tracing::info!(
            plugin = PLUGIN_NAME,
            source_id = %record.id,
            mpd_base = %prefix,
            dropped,
            "library.remove_source: dropped this source's tracks \
             from stored playlists"
        ),
        Err(e) => tracing::warn!(
            plugin = PLUGIN_NAME,
            source_id = %record.id,
            mpd_base = %prefix,
            error = %e,
            "library.remove_source: stored playlist drop failed; \
             the detach still proceeds"
        ),
    }
}

/// Hand a USB source's removal to the plugin that owns the
/// volume.
///
/// The mount target is always `/var/lib/evo/music/USB/<stable-id>`
/// (the wrapper composes it that way), so the leaf of the record's
/// mount path is the id `storage.usb.safe_remove` expects.
///
/// Returns once the volume is off the host. This caller then
/// scrubs and drops the row — USB is told not to dispatch back.
async fn remove_usb_via_safe_remove(
    ctx: &LibraryContext,
    source_id: &str,
    record: &SourceRecord,
) -> Result<(), VerbError> {
    let Some(dispatcher) = ctx.shelf_dispatcher.as_ref() else {
        return Err(VerbError::Mpd {
            verb: "remove_source".into(),
            reason: format!(
                "remove_source: usb source {source_id} must be detached by                  storage.usb, but LoadContext.shelf_request_dispatcher was                  None at admission"
            ),
        });
    };
    let Some(stable_id) =
        record.mount_path.file_name().map(|s| s.to_string_lossy())
    else {
        return Err(VerbError::Mpd {
            verb: "remove_source".into(),
            reason: format!(
                "remove_source: usb source {source_id} has no mount leaf to                  name a volume with"
            ),
        });
    };
    let payload = serde_json::json!({
        "stable_id": stable_id,
        "library_source_id": source_id,
        "retract_library": false,
        // This call released the queue a moment ago, on its own
        // connection. USB must not reach back for it: audio.queue
        // is this same OOP process, and a dispatch into it from
        // here is the nested-verb wait all over again.
        "release_queue": false,
    });
    let bytes = serde_json::to_vec(&payload).map_err(|e| VerbError::Mpd {
        verb: "remove_source".into(),
        reason: e.to_string(),
    })?;
    // The handoff is a nested dispatch. It holds network_admin as
    // the framework's plugin principal, and at a household level
    // that protects that group it carries the sitting of the
    // operator whose library.remove_source this is. Without one,
    // the steward refuses it by name, and that name goes back to
    // the glass: household_policy_locked opens the household door,
    // where a bare 400 told the operator nothing.
    dispatcher
        .dispatch("storage.usb", "storage.usb.safe_remove", bytes, None)
        .await
        .map_err(|e| match e {
            ShelfDispatchError::Refused { subclass, detail } => {
                VerbError::Refused {
                    verb: "remove_source".into(),
                    subclass,
                    reason: detail,
                }
            }
            other => VerbError::Mpd {
                verb: "remove_source".into(),
                reason: format!("storage.usb.safe_remove refused: {other}"),
            },
        })?;
    Ok(())
}

/// How long to wait for a scrub's `update` job to finish before
/// giving up on re-counting the floor.
const SCRUB_SETTLE_DEADLINE: Duration = Duration::from_millis(1_500);

/// How long to wait for the new USB name to land in MPD before
/// rewriting leftover queue URIs. `addid` needs the song in
/// the database. The verb budget is 30 s; this leaves headroom
/// for the rewrite itself.
const REWRITE_SETTLE_DEADLINE: Duration = Duration::from_secs(20);

/// How often to ask MPD whether the update job is still running.
const SCRUB_SETTLE_POLL: Duration = Duration::from_millis(50);

/// Wait until an `update` job has left `updating_db`.
///
/// `MpdConnection::update` ACKs when the job is *queued*, not when
/// it has run: MPD still holds every row under the scrubbed path
/// until the job completes. Re-counting on the ACK reads a
/// database that has not pruned, which is how the floor kept
/// reporting songs that left with the stick. The same wait is
/// what lets `addid` of a rewritten USB URI see the new name.
///
/// The grace is the scan watcher's: `updating_db` missing on the
/// first poll means MPD has not picked the job up yet, not that it
/// has finished, so two consecutive clear polls are required.
///
/// Returns false on timeout or a transport error — the caller then
/// leaves the counts alone rather than writing a number it could
/// not verify.
async fn wait_for_update_to_settle(
    conn: &mut MpdConnection,
    budget: Duration,
    why: &str,
) -> bool {
    let deadline = Instant::now() + budget;
    let mut consecutive_clear = 0u8;
    loop {
        match conn.status().await {
            Ok(status) => {
                if status.updating_db.is_some() {
                    consecutive_clear = 0;
                } else {
                    consecutive_clear = consecutive_clear.saturating_add(1);
                    if consecutive_clear >= 2 {
                        return true;
                    }
                }
            }
            Err(e) => {
                tracing::debug!(
                    plugin = PLUGIN_NAME,
                    why,
                    error = %e,
                    "status read failed while waiting for an update to settle"
                );
                return false;
            }
        }
        if Instant::now() >= deadline {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                why,
                "update did not settle within the deadline"
            );
            return false;
        }
        tokio::time::sleep(SCRUB_SETTLE_POLL).await;
    }
}

async fn wait_for_scrub_to_settle(conn: &mut MpdConnection) -> bool {
    wait_for_update_to_settle(conn, SCRUB_SETTLE_DEADLINE, "remove_source")
        .await
}

/// Re-count the floor source from MPD's database.
///
/// Uses the enumerator the reconciler and scan-terminal use, over
/// the same database-relative base. Best-effort: a source whose
/// count could not be re-read keeps the count it has rather than
/// being written to zero.
async fn settle_local_internal_counts(
    ctx: &LibraryContext,
    conn: &mut MpdConnection,
) {
    let Some(record) = ctx.registry.get(LOCAL_INTERNAL_SOURCE_ID).await else {
        return;
    };
    let Ok(base) = mpd_database_relative_path(
        &ctx.music_directory,
        &record.mount_path,
        "",
    ) else {
        return;
    };
    let Ok(songs) =
        crate::sticker_reconciler::enumerate_songs_under_mount(conn, &base)
            .await
    else {
        return;
    };
    let total = songs.len().min(u32::MAX as usize) as u32;
    let available = if record.state.is_reachable() {
        total
    } else {
        0
    };
    if let Err(e) = ctx
        .registry
        .update_track_counts(LOCAL_INTERNAL_SOURCE_ID, total, available)
        .await
    {
        tracing::debug!(
            plugin = PLUGIN_NAME,
            error = %e,
            "remove_source: local-internal re-count failed"
        );
    }
}

pub(crate) async fn handle_probe_source(
    ctx: &LibraryContext,
    payload: ProbeSourcePayload,
) -> Result<ProbeSourceResponse, VerbError> {
    check_version(payload.v, "library.probe_source")?;
    let record =
        ctx.registry.get(&payload.source_id).await.ok_or_else(|| {
            VerbError::UnknownSource {
                source_id: payload.source_id.clone(),
            }
        })?;
    let budget = std::time::Duration::from_millis(PROBE_BUDGET_MS);
    let outcome = probe_source(&record, budget).await;
    let probed_at = now_ms();
    if let Err(e) = ctx
        .registry
        .transition(&payload.source_id, outcome.new_state.clone())
        .await
    {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            source_id = %payload.source_id,
            error = %e,
            "library.probe_source: registry transition failed"
        );
    }
    publish_subjects(ctx).await;
    Ok(ProbeSourceResponse {
        v: LIBRARY_PAYLOAD_VERSION,
        source_id: payload.source_id,
        state: outcome.new_state,
        probed_at_ms: probed_at,
        probe_duration_ms: outcome.elapsed.as_millis() as u64,
    })
}

pub(crate) async fn handle_wake_source(
    ctx: &LibraryContext,
    payload: WakeSourcePayload,
) -> Result<WakeSourceResponse, VerbError> {
    check_version(payload.v, "library.wake_source")?;
    let record =
        ctx.registry.get(&payload.source_id).await.ok_or_else(|| {
            VerbError::UnknownSource {
                source_id: payload.source_id.clone(),
            }
        })?;
    // Wake handler is type-dispatched. The cloud + DLNA
    // substrate is not yet landed in this crate, so wake for
    // those source kinds returns passive-probe semantics
    // (no side effects, the registry record is returned as-is).
    let woke = !matches!(
        record.kind,
        SourceKind::CloudGdrive { .. }
            | SourceKind::CloudOnedrive { .. }
            | SourceKind::NetworkDlna { .. }
    );
    // Either way, run a probe + transition.
    let outcome = probe_source(
        &record,
        std::time::Duration::from_millis(PROBE_BUDGET_MS),
    )
    .await;
    if let Err(e) = ctx
        .registry
        .transition(&payload.source_id, outcome.new_state.clone())
        .await
    {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            source_id = %payload.source_id,
            error = %e,
            "library.wake_source: registry transition failed"
        );
    }
    publish_subjects(ctx).await;
    Ok(WakeSourceResponse {
        v: LIBRARY_PAYLOAD_VERSION,
        source_id: payload.source_id,
        woke,
        state: outcome.new_state,
    })
}

pub(crate) async fn handle_update_source(
    ctx: &LibraryContext,
    conn: &mut MpdConnection,
    payload: UpdateSourcePayload,
) -> Result<UpdateSourceResponse, VerbError> {
    check_version(payload.v, "library.update_source")?;
    let record =
        ctx.registry.get(&payload.source_id).await.ok_or_else(|| {
            VerbError::UnknownSource {
                source_id: payload.source_id.clone(),
            }
        })?;
    // Offline source MUST NOT trigger MPD update — the
    // source-offline-never-triggers-update invariant.
    if matches!(record.state, SourceState::Offline { .. }) {
        return Err(VerbError::SourceOffline {
            source_id: payload.source_id.clone(),
        });
    }
    // MPD's `update` / `rescan` take a database-relative path
    // rooted at music_directory, NOT an absolute filesystem
    // path. Passing an absolute path triggers MPD's "Malformed
    // path" refusal — the same shape mistake browse_library
    // made before its fix. Convert the source's mount_path to
    // the music_directory-relative form before dispatch.
    let path = mpd_database_relative_path(
        &ctx.music_directory,
        &record.mount_path,
        "",
    )
    .map_err(|e| match e {
        VerbError::SourceOutsideMusicDirectory {
            mount_path,
            music_directory,
            ..
        } => VerbError::SourceOutsideMusicDirectory {
            source_id: payload.source_id.clone(),
            mount_path,
            music_directory,
        },
        other => other,
    })?;
    // MPD's update with empty-path is the database-root case;
    // pass None so the wire frame becomes `update` (root) vs.
    // `update PATH`.
    let path_arg = if path.is_empty() {
        None
    } else {
        Some(path.as_str())
    };
    let result = if payload.force_rescan {
        conn.rescan(path_arg).await
    } else {
        conn.update(path_arg).await
    };
    result.map_err(|e| VerbError::Mpd {
        verb: "update_source".to_string(),
        reason: e.to_string(),
    })?;
    publish_subjects(ctx).await;
    Ok(UpdateSourceResponse {
        v: LIBRARY_PAYLOAD_VERSION,
        source_id: payload.source_id,
        scan_started: true,
    })
}

pub(crate) async fn handle_browse_library(
    ctx: &LibraryContext,
    conn: &mut MpdConnection,
    payload: BrowseLibraryPayload,
) -> Result<serde_json::Value, VerbError> {
    check_version(payload.v, "library.browse_library")?;
    let record =
        ctx.registry.get(&payload.source_id).await.ok_or_else(|| {
            VerbError::UnknownSource {
                source_id: payload.source_id.clone(),
            }
        })?;
    let path = payload.path.clone().unwrap_or_default();

    // Resolve pagination. Both fields optional; when absent
    // the endpoint returns the first page at the kind-specific
    // default with `truncated: true` / `next_page` when more
    // remain. Local/NAS hard-cap is BROWSE_HARD_CAP; DLNA is
    // bounded to the ContentDirectory SOAP caps published on
    // evo-dlna (`DLNA_PAGE_DEFAULT` / `DLNA_PAGE_HARD_CAP`).
    let page = payload.page.unwrap_or(0);
    let (default_size, hard_cap) =
        if matches!(record.kind, SourceKind::NetworkDlna { .. }) {
            (
                evo_dlna::DLNA_PAGE_DEFAULT as usize,
                evo_dlna::DLNA_PAGE_HARD_CAP as usize,
            )
        } else {
            (BROWSE_HARD_CAP, BROWSE_HARD_CAP)
        };
    let requested_size = payload.page_size.unwrap_or(default_size);
    let page_size = requested_size.clamp(1, hard_cap);
    let range_start = page.saturating_mul(page_size);

    // Serve from cache on Offline; refresh on Online/Degraded.
    if matches!(
        record.state,
        SourceState::Offline { .. } | SourceState::Retired
    ) {
        let cache = ctx.browse_cache.lock().await;
        let cached = cache
            .get(&(payload.source_id.clone(), path.clone()))
            .cloned();
        drop(cache);
        // The cache holds the listing as MPD gave it; what the
        // operator has forgotten is taken out on the way to the
        // answer, so forgetting needs no refresh.
        let full_entries: Vec<serde_json::Value> =
            crate::forgotten_tracks::omit_forgotten(
                cached.map(|c| c.entries).unwrap_or_default(),
                &ctx.forgotten.snapshot().await,
            );
        let (page_entries, next_page, truncated) =
            paginate(&full_entries, range_start, page_size);
        return Ok(json!({
            "v":            LIBRARY_PAYLOAD_VERSION,
            "source_id":    payload.source_id,
            "path":         path,
            "entries":      page_entries,
            "stale":        true,
            "source_state": record.state,
            "page":         page,
            "page_size":    page_size,
            "total":        full_entries.len(),
            "truncated":    truncated,
            "next_page":    next_page,
        }));
    }
    // NetworkDlna: paged ContentDirectory Browse via
    // source.dlna's peer-shelf verb. playback.mpd is no longer a
    // UPnP SOAP client — that transport ownership belongs to the
    // plugin whose manifest declares the `dlna:` URI scheme.
    if let SourceKind::NetworkDlna { service_id, .. } = &record.kind {
        let Some(dispatcher) = ctx.shelf_dispatcher.as_ref() else {
            return Err(VerbError::Mpd {
                verb: "browse_library".into(),
                reason: format!(
                    "browse_library: dlna source {} requires the peer-shelf \
                     dispatcher, but LoadContext.shelf_request_dispatcher was \
                     None at admission — the plugin was loaded without a \
                     dispatcher wired (steward has not seeded one on this \
                     transport)",
                    payload.source_id
                ),
            });
        };
        return browse_dlna_via_source_dlna(
            dispatcher,
            &payload.source_id,
            service_id,
            &path,
            page,
            page_size,
            &record.state,
        )
        .await;
    }

    // Online / Degraded / Probing: read from MPD.
    //
    // MPD's `lsinfo` takes a **database-relative path** rooted at
    // `music_directory`, NOT an absolute filesystem path. Passing
    // an absolute path triggers MPD's filesystem-traversal guard
    // and refuses on TCP connections with
    // "Access to local files via TCP is not allowed" — the same
    // refusal a malicious TCP client trying to enumerate
    // `/etc/shadow` would receive. The handler MUST convert the
    // source's mount_path + the operator-supplied browse path
    // into a single database-relative path before issuing lsinfo.
    let mpd_path = mpd_database_relative_path(
        &ctx.music_directory,
        &record.mount_path,
        &path,
    )
    .map_err(|e| match e {
        VerbError::SourceOutsideMusicDirectory {
            mount_path,
            music_directory,
            ..
        } => VerbError::SourceOutsideMusicDirectory {
            source_id: payload.source_id.clone(),
            mount_path,
            music_directory,
        },
        other => other,
    })?;
    let entries = conn.lsinfo(&mpd_path).await.map_err(|e| VerbError::Mpd {
        verb: "browse_library".to_string(),
        reason: e.to_string(),
    })?;
    // Drop mount points whose source is gone before rendering.
    // MPD lists what is on disk; the floor lists what the
    // registry still owns.
    let live = ctx.registry.snapshot().await;
    let entries: Vec<MpdLibraryEntry> = entries
        .into_iter()
        .filter(|e| match e {
            MpdLibraryEntry::Directory { path, .. } => {
                floor_lists_directory(path, &ctx.music_directory, &live)
            }
            _ => true,
        })
        .collect();
    let render_ctx = RenderCtx {
        music_directory: &ctx.music_directory,
    };
    let rendered: Vec<serde_json::Value> = with_artwork_hashes(
        entries
            .iter()
            .map(|e| render_library_entry(e, Some(render_ctx)))
            .collect(),
        &ctx.artwork_hashes,
    );
    // Cache the fresh listing (full, unpaginated — the cache is
    // the source of truth for subsequent page requests without
    // re-issuing lsinfo).
    {
        let mut cache = ctx.browse_cache.lock().await;
        cache.insert(
            (payload.source_id.clone(), path.clone()),
            CachedBrowse {
                entries: rendered.clone(),
                fetched_at_ms: now_ms(),
            },
        );
    }
    // Cached as MPD gave it; answered without what the operator
    // has forgotten.
    let shown = crate::forgotten_tracks::omit_forgotten(
        rendered,
        &ctx.forgotten.snapshot().await,
    );
    let (page_entries, next_page, truncated) =
        paginate(&shown, range_start, page_size);
    Ok(json!({
        "v":            LIBRARY_PAYLOAD_VERSION,
        "source_id":    payload.source_id,
        "path":         path,
        "entries":      page_entries,
        "stale":        false,
        "source_state": record.state,
        "page":         page,
        "page_size":    page_size,
        "total":        shown.len(),
        "truncated":    truncated,
        "next_page":    next_page,
    }))
}

/// Payload for the four facet-browse verbs
/// (`library.browse_by_artist`, `_album`, `_genre`, `_year`).
///
/// The verb has two modes:
///
/// 1. **Enumeration** — the default when `select` is absent.
///    Returns a paged list of distinct facet values (artist
///    names / album names / genre labels / year strings).
///    Pagination shape mirrors [`BrowseLibraryPayload`]:
///    `page` + `page_size` both optional; response envelope
///    carries `next_page` + `truncated` + `total` so the UI
///    can scroll a long facet list without fetching
///    everything at once.
///
/// 2. **Drill** — when `select` is present. Returns the paged
///    list of TRACKS matching the selector, in the file-entry
///    shape [`handle_search_library`] uses (`uri`, `title`,
///    `artist`, `album`, `artwork_url`, `duration_ms`,
///    classical fields). Same pagination envelope.
#[derive(Debug, Deserialize)]
pub(crate) struct BrowseByTagPayload {
    pub(crate) v: u32,
    #[serde(default)]
    pub(crate) page: Option<usize>,
    #[serde(default)]
    pub(crate) page_size: Option<usize>,
    /// When present the verb switches to drill mode: returns
    /// the tracks matching the selector on the target tag,
    /// scoped by any parent context. When absent the verb
    /// returns the facet enumeration.
    #[serde(default)]
    pub(crate) select: Option<BrowseSelector>,
}

/// Facet-drill selector. The target tag is the verb's tag
/// (album / artist / genre / year); `value` is the value on
/// that tag to filter tracks by. `parent`, when present, adds
/// a second (tag, value) constraint that MPD ANDs into the
/// find — e.g. albums named "Older" credited to multiple
/// artists distinguish via `parent = {tag: "albumartist",
/// value: "George Michael"}`.
#[derive(Debug, Deserialize)]
pub(crate) struct BrowseSelector {
    pub(crate) value: String,
    #[serde(default)]
    pub(crate) parent: Option<BrowseSelectorParent>,
}

/// Parent context for a drill selector — a second
/// `(tag, value)` pair the drill constrains on.
#[derive(Debug, Deserialize)]
pub(crate) struct BrowseSelectorParent {
    pub(crate) tag: String,
    pub(crate) value: String,
}

/// Return the paged distinct values for a single MPD tag, OR
/// the paged tracks matching a selector when the payload
/// carries one.
///
/// Common core for all four facet-browse verbs — the caller
/// supplies the tag protocol string (`artist`, `album`,
/// `genre`, `date`) and the verb name for error attribution.
///
/// **Enumeration path** (payload.select absent): issues the
/// MPD `list <tag>` command (or `listallinfo` for the album
/// facet's folder-anchored identity path), applies value
/// post-processing (year extraction from MPD's `date`), sorts
/// case-insensitively, and paginates. Album enumeration
/// derives folder-anchored identity via
/// [`canonical_album_folder`] on every track's parent
/// directory, groups tracks per canonical folder, derives
/// `album` (majority-vote clean tag with folder-basename
/// fallback), `artist` (albumartist-consistent → artist-
/// majority → `"Various Artists"`), and emits `album_id`
/// (opaque canonical folder key) alongside a `cover_url`
/// keyed on a representative track's `mpd-path` scheme so the
/// framework's sidecar → embedded → online cascade decides
/// the cover — the cover cannot be broken by a bad tag. Artist
/// enumeration carries a `cover_url` on the `artist-name`
/// scheme, which the framework artwork endpoint resolves to
/// validated bytes.
///
/// It previously also carried an `artwork_lookup` object naming
/// the shelf, request type and payload for the URL-returning
/// artist verb, so a client could dispatch per tile and paint
/// the provider URL directly. That is a second paint path, and
/// a paint path that skips the byte walk skips every check the
/// byte walk performs — placeholder rejection above all. A
/// client painting that URL shows images the serve path would
/// refuse. The field is removed rather than documented, because
/// a wire field is an invitation: the current UI ignored it, but
/// the next consumer would not have.
///
/// **Drill path** (payload.select present): issues MPD
/// `find <tag> <value>` (case-sensitive exact) or, when the
/// selector carries a parent, `find <tag> <value>
/// <parent_tag> <parent_value>` for the multi-tag AND. Year
/// selection uses `search date <YYYY>` (substring) so files
/// tagged `1996-05-13` still match the operator's `1996`
/// bucket. Renders each returned track via
/// [`render_library_entry`] — identical shape to
/// [`handle_search_library`].
pub(crate) async fn handle_browse_by_tag(
    conn: &mut MpdConnection,
    ctx: &LibraryContext,
    payload: BrowseByTagPayload,
    verb_name: &'static str,
    tag: &'static str,
    facet_key: &'static str,
    post_process: fn(String) -> Option<String>,
) -> Result<serde_json::Value, VerbError> {
    check_version(payload.v, verb_name)?;
    let page = payload.page.unwrap_or(0);
    let requested_size = payload.page_size.unwrap_or(BROWSE_HARD_CAP);
    let page_size = requested_size.clamp(1, BROWSE_HARD_CAP);
    let range_start = page.saturating_mul(page_size);

    // What the operator has forgotten, once for this answer.
    let forgotten = ctx.forgotten.snapshot().await;
    let hashes = &ctx.artwork_hashes;

    // Drill path — return TRACKS matching the selector, minus
    // what the operator has forgotten.
    if let Some(selector) = payload.select.as_ref() {
        return drill_by_tag(
            conn, verb_name, tag, facet_key, selector, page, page_size,
            &forgotten, hashes,
        )
        .await;
    }

    // Enumeration path.
    //
    // Dispatch on `facet_key` because the three families have
    // fundamentally different identity models:
    //
    // - Album: **folder-anchored** identity via
    //   [`canonical_album_folder`] — the album unit is the
    //   containing directory. Multi-disc subfolders and disc-
    //   suffix sibling folders roll up; title / artist derive
    //   from consistent tag population OR the folder basename
    //   fallback; cover cascade keys on a representative track
    //   path (mpd-path), not on the artist|album tag tuple.
    //   Prior art: Plex / Jellyfin / Roon / Picard / beets —
    //   the folder is the album unit. See
    //   [`enumerate_albums_via_folder`].
    // - Artist: multi-artist credits fan out into their
    //   individual entities via
    //   [`split_artist_credit`] — a credit like
    //   `Al Di Meola, John McLaughlin & Paco de Lucía` yields
    //   three tiles, not one compound tile. Prior art:
    //   MusicBrainz artist-credit model, Roon, Plex, Apple,
    //   Spotify. See [`enumerate_artists_via_fanout`].
    // - Genre / year: distinct raw values with post-processing
    //   (year extraction) and case-insensitive dedupe. See
    //   [`enumerate_generic_facet`].
    let rendered: Vec<serde_json::Value> = match facet_key {
        "album" => {
            enumerate_albums_via_folder(conn, verb_name, &forgotten, hashes)
                .await?
        }
        "artist" => {
            enumerate_artists_via_fanout(conn, tag, verb_name, post_process)
                .await?
        }
        _ => {
            enumerate_generic_facet(
                conn,
                tag,
                facet_key,
                verb_name,
                post_process,
            )
            .await?
        }
    };
    let (page_entries, next_page, truncated) =
        paginate(&rendered, range_start, page_size);
    Ok(json!({
        "v":         LIBRARY_PAYLOAD_VERSION,
        "facet":     facet_key,
        "entries":   page_entries,
        "page":      page,
        "page_size": page_size,
        "total":     rendered.len(),
        "truncated": truncated,
        "next_page": next_page,
    }))
}

/// Folder-anchored album tile.
///
/// The album unit is the containing directory — see
/// [`canonical_album_folder`] for the rollup vocabulary
/// (bare `Disc N` subfolders, `(Disc N)` / `- CD N` / `vol2`
/// sibling folders). Everything on this record is derived
/// from the population of tracks inside one canonical folder;
/// none of it is a function of the artist|album tag tuple.
///
/// Shared between the browse-by-album enumeration path and the
/// drill-by-album path so both dispatch off the same
/// identity.
#[derive(Debug, Clone)]
pub(crate) struct AlbumTile {
    /// Rolled-up canonical folder key. Grouping identity.
    pub(crate) canonical_folder: String,
    /// Display title. Derived from consistent album tag when
    /// available (majority-vote of `clean_album_title(raw)`
    /// across tracks in this folder), else the folder basename
    /// (cleaned).
    pub(crate) display_title: String,
    /// Display artist. Derived from consistent `albumartist`
    /// tag → consistent per-track `artist` tag → `"Various
    /// Artists"`. Never empty — the memo requires a rendered
    /// artist on every tile.
    pub(crate) display_artist: String,
    /// First track in the folder (deterministic sort). Drives
    /// the `mpd-path`-scheme cover URL; the framework artwork
    /// cascade (sidecar → embedded → online) resolves from
    /// this track's on-disk neighbourhood.
    pub(crate) representative_track_path: String,
    /// Every File entry in the canonical folder, in sorted
    /// order. Feeds the drill path (returned to the operator
    /// as tracks) without a second MPD roundtrip.
    pub(crate) tracks: Vec<MpdLibraryEntry>,
    /// Which source [`derive_album_title`] chose: `"tag"` or
    /// `"folder"`. Emitted on the identity-decision log line
    /// and retained on the tile for tests and downstream
    /// callers that want to audit the decision without
    /// re-parsing the log.
    #[allow(dead_code)]
    pub(crate) title_source: &'static str,
    /// Which source [`derive_album_artist`] chose:
    /// `"albumartist_consistent"` / `"artist_majority"` /
    /// `"various_fallback"`. Emitted on the identity-decision
    /// log line and retained for the same test-audit reason as
    /// `title_source`.
    #[allow(dead_code)]
    pub(crate) artist_source: &'static str,
}

impl AlbumTile {
    /// Track count = number of File entries in the canonical
    /// folder the operator has not forgotten. A tile whose count
    /// is zero is not shown.
    pub(crate) fn remaining_track_count(
        &self,
        forgotten: &std::collections::BTreeSet<String>,
    ) -> u64 {
        self.tracks
            .iter()
            .filter(|t| match t {
                MpdLibraryEntry::File { path, .. } => !forgotten.contains(path),
                _ => false,
            })
            .count() as u64
    }
}

/// Resolve every album MPD knows about via folder-anchored
/// identity.
///
/// One `listallinfo` roundtrip walks the entire database and
/// aggregates per canonical folder (multi-disc subfolders and
/// disc-suffix sibling folders roll up automatically via
/// [`canonical_album_folder`]). For each folder group:
///
/// - **Title**: majority-vote across `clean_album_title(raw)`
///   values from every track's `Album` tag. If ≥ 50 % of
///   tagged tracks agree on a non-empty cleaned title, that's
///   the display; otherwise the folder basename (cleaned) wins
///   — no tag inconsistency can blank or fragment a title.
/// - **Artist**: consistent `AlbumArtist` (majority-vote,
///   non-empty) → consistent per-track `Artist` (same rule)
///   → `"Various Artists"`. Never empty.
/// - **Cover source**: the folder's alphabetically-first
///   track; the `mpd-path`-scheme resolver handles the
///   embedded → folder-sidecar → online cascade so a bad tag
///   cannot break the cover.
///
/// Cost: for a 100 k-track library `listallinfo` is roughly
/// one second over the Unix socket (same shape the works
/// aggregation path pays); small libraries stay sub-second.
pub(crate) async fn resolve_album_tiles(
    conn: &mut MpdConnection,
    verb_name: &'static str,
) -> Result<Vec<AlbumTile>, VerbError> {
    let entries = conn.listallinfo("").await.map_err(|e| VerbError::Mpd {
        verb: verb_name.to_string(),
        reason: e.to_string(),
    })?;

    struct FolderAgg {
        tracks: Vec<MpdLibraryEntry>,
        album_tag_votes: HashMap<String, u64>,
        albumartist_tag_votes: HashMap<String, u64>,
        artist_tag_votes: HashMap<String, u64>,
    }
    let mut folders: HashMap<String, FolderAgg> = HashMap::new();
    for entry in entries {
        let path_ref = match &entry {
            MpdLibraryEntry::File { path, .. } => path.clone(),
            _ => continue,
        };
        let canonical = canonical_album_folder(&path_ref);
        if canonical.is_empty() {
            continue;
        }
        let MpdLibraryEntry::File {
            album,
            albumartist,
            artist,
            ..
        } = &entry
        else {
            unreachable!("guarded above");
        };
        let cleaned_album = album.as_deref().map(clean_album_title);
        let raw_albumartist = albumartist.clone().unwrap_or_default();
        let raw_artist = artist.clone().unwrap_or_default();

        let agg = folders.entry(canonical).or_insert_with(|| FolderAgg {
            tracks: Vec::new(),
            album_tag_votes: HashMap::new(),
            albumartist_tag_votes: HashMap::new(),
            artist_tag_votes: HashMap::new(),
        });
        if let Some(clean) = cleaned_album {
            if !clean.is_empty() {
                *agg.album_tag_votes.entry(clean).or_insert(0) += 1;
            }
        }
        if !raw_albumartist.trim().is_empty() {
            *agg.albumartist_tag_votes
                .entry(raw_albumartist)
                .or_insert(0) += 1;
        }
        if !raw_artist.trim().is_empty() {
            *agg.artist_tag_votes.entry(raw_artist).or_insert(0) += 1;
        }
        agg.tracks.push(entry);
    }

    let mut tiles: Vec<AlbumTile> = Vec::with_capacity(folders.len());
    for (canonical, mut agg) in folders {
        agg.tracks.sort_by(|a, b| match (a, b) {
            (
                MpdLibraryEntry::File { path: pa, .. },
                MpdLibraryEntry::File { path: pb, .. },
            ) => pa.cmp(pb),
            _ => std::cmp::Ordering::Equal,
        });
        let representative_track_path = match agg.tracks.first() {
            Some(MpdLibraryEntry::File { path, .. }) => path.clone(),
            _ => String::new(),
        };
        let folder_basename = canonical_folder_basename(&canonical);
        let track_count = agg.tracks.len() as u64;
        let (display_title, title_source) =
            derive_album_title(&agg.album_tag_votes, &folder_basename);
        let (display_artist, artist_source) = derive_album_artist(
            &agg.albumartist_tag_votes,
            &agg.artist_tag_votes,
        );
        tracing::info!(
            album = %display_title,
            artist = %display_artist,
            folder = %canonical,
            title_source,
            artist_source,
            track_count,
            "browse.album.identity"
        );
        tiles.push(AlbumTile {
            canonical_folder: canonical,
            display_title,
            display_artist,
            representative_track_path,
            tracks: agg.tracks,
            title_source,
            artist_source,
        });
    }
    tiles.sort_by(|a, b| {
        a.display_title
            .to_lowercase()
            .cmp(&b.display_title.to_lowercase())
            .then_with(|| a.display_title.cmp(&b.display_title))
    });
    Ok(tiles)
}

/// Last `/`-delimited segment of a canonical folder path, used
/// as a fallback album title when the tag population fails the
/// majority-vote test.
fn canonical_folder_basename(canonical: &str) -> String {
    let trimmed = canonical.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(idx) => trimmed[idx + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// Title derivation with observability tag: `"tag"` when the
/// cleaned `Album` tag population passes majority-vote,
/// `"folder"` when it falls through to the folder basename.
fn derive_album_title(
    album_tag_votes: &HashMap<String, u64>,
    folder_basename: &str,
) -> (String, &'static str) {
    if let Some(majority) = pick_majority(album_tag_votes) {
        return (majority, "tag");
    }
    (clean_album_title(folder_basename), "folder")
}

/// Artist derivation with observability tag. Order: consistent
/// `AlbumArtist` → consistent per-track `Artist` → `"Various
/// Artists"`. Never empty — the memo requires a rendered
/// artist on every tile even when tags are absent.
fn derive_album_artist(
    albumartist_tag_votes: &HashMap<String, u64>,
    artist_tag_votes: &HashMap<String, u64>,
) -> (String, &'static str) {
    if let Some(majority) = pick_majority(albumartist_tag_votes) {
        return (artist_display_form(&majority), "albumartist_consistent");
    }
    if let Some(majority) = pick_majority(artist_tag_votes) {
        return (artist_display_form(&majority), "artist_majority");
    }
    ("Various Artists".to_string(), "various_fallback")
}

/// Pick the majority value from a vote-count map (≥ 50 % of
/// the total counted). Returns `None` when the map is empty or
/// when no value clears the threshold.
/// Pick the STRICT majority value from a vote-count map
/// (> 50 % of the total counted).
///
/// DEFECT-3 fix: two changes on the prior shape.
///
/// 1. **Strict `>` threshold instead of `>=`**. A 2-2 tie
///    used to be accepted as a "majority" and stamped
///    `title_source="tag"`; now a tie falls through to the
///    caller's next tier (folder basename for the album
///    title; per-track ARTIST or `"Various Artists"` for the
///    album artist). Ties are not majorities.
/// 2. **Deterministic tiebreak** on the max-by-count pick.
///    The prior `iter().max_by_key(|(_, c)| c)` walked the
///    HashMap's un-ordered iterator, so two candidates with
///    the same count picked whichever the hash landed first
///    — the tile title could flip between process restarts.
///    Now ties on count break on the value string (Ord),
///    which is stable across runs.
///
/// Returns `None` when the map is empty, when total votes
/// are zero, or when no value clears the strict majority
/// threshold.
fn pick_majority(votes: &HashMap<String, u64>) -> Option<String> {
    if votes.is_empty() {
        return None;
    }
    let total: u64 = votes.values().sum();
    if total == 0 {
        return None;
    }
    let (best, best_count) =
        votes.iter().max_by(|(a_val, a_cnt), (b_val, b_cnt)| {
            a_cnt.cmp(b_cnt).then_with(|| a_val.cmp(b_val))
        })?;
    if best_count.saturating_mul(2) > total {
        Some(best.clone())
    } else {
        None
    }
}

/// Browse-by-album enumeration.
///
/// Emits `{album, album_id, artist, cover_url, track_count}`
/// tiles keyed on folder-anchored identity. The `album_id` is
/// the opaque canonical-folder key downstream surfaces can
/// pass back as `select.value` to drill by identity when they
/// have it; `album` remains the display title so existing
/// operator-visible surfaces render without knowing the ID
/// contract.
///
/// The `cover_url` scheme is `mpd-path` targeting the folder's
/// alphabetically-first track. The framework artwork cascade
/// (sidecar → embedded → online) runs against that track's
/// neighbourhood — the cover cannot be broken by a bad
/// `Album` / `AlbumArtist` tag.
async fn enumerate_albums_via_folder(
    conn: &mut MpdConnection,
    verb_name: &'static str,
    forgotten: &std::collections::BTreeSet<String>,
    hashes: &crate::artwork_hash::ArtworkHashIndex,
) -> Result<Vec<serde_json::Value>, VerbError> {
    let tiles = resolve_album_tiles(conn, verb_name).await?;
    let rendered = tiles
        .into_iter()
        .filter_map(|tile| {
            // A tile counts the tracks the operator has not
            // forgotten, and goes when none of them remain.
            let remaining = tile.remaining_track_count(forgotten);
            if remaining == 0 {
                return None;
            }
            let cover_url = evo_device_audio_shared::artwork_target_url_sized(
                "mpd-path",
                &tile.representative_track_path,
                Some("small"),
            );
            let mut row = json!({
                "album":       tile.display_title,
                "album_id":    tile.canonical_folder,
                "artist":      tile.display_artist,
                "cover_url":   cover_url,
                "track_count": remaining,
            });
            crate::artwork_hash::attach(
                &mut row,
                hashes.hash_for_folder(&tile.canonical_folder),
            );
            Some(row)
        })
        .collect();
    Ok(rendered)
}

/// Browse-by-artist enumeration with multi-artist fan-out.
///
/// Prior art (MusicBrainz artist-credit model; Roon, Plex,
/// Apple, Spotify): a joined credit like `A, B & C` is a
/// multi-artist collaboration — the browse facet lists each
/// contributor as a first-class tile.
///
/// Sources consulted for the tile pool:
///
/// 1. The requested `tag` (typically `albumartist`) —
///    fan-out via [`split_artist_credit`] catches compound
///    credits placed directly on the album's primary-artist
///    tag.
/// 2. When the primary source is `albumartist`, the per-track
///    `artist` tags are also consulted — this catches
///    contributors on `ALBUMARTIST="Various Artists"`
///    compilation albums (Verve-style Paco/Al/John where the
///    individuals appear only on the per-track tag).
///
/// Within a group (a fold-key bucket) the display form is the
/// most-common cleaned form; ties broken by longest chars so a
/// diacritic-carrying variant (`Céline Dion`) wins over its
/// stripped twin (`Celine Dion`).
async fn enumerate_artists_via_fanout(
    conn: &mut MpdConnection,
    tag: &'static str,
    verb_name: &'static str,
    post_process: fn(String) -> Option<String>,
) -> Result<Vec<serde_json::Value>, VerbError> {
    let primary_raw = conn.list_tag(tag).await.map_err(|e| VerbError::Mpd {
        verb: verb_name.to_string(),
        reason: e.to_string(),
    })?;

    let mut groups: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let ingest =
        |raw: String, groups: &mut HashMap<String, HashMap<String, usize>>| {
            for member in split_artist_credit(&raw) {
                let key = artist_fold_key(&member);
                if key.is_empty() {
                    continue;
                }
                *groups.entry(key).or_default().entry(member).or_insert(0) += 1;
            }
        };

    for raw in primary_raw.into_iter().filter_map(post_process) {
        ingest(raw, &mut groups);
    }
    if tag == "albumartist" {
        let secondary_raw =
            conn.list_tag("artist").await.map_err(|e| VerbError::Mpd {
                verb: verb_name.to_string(),
                reason: e.to_string(),
            })?;
        for raw in secondary_raw {
            ingest(raw, &mut groups);
        }
    }

    let mut displays: Vec<String> = groups
        .into_values()
        .filter_map(|forms| {
            forms
                .into_iter()
                .max_by(|a, b| {
                    a.1.cmp(&b.1).then_with(|| {
                        a.0.chars().count().cmp(&b.0.chars().count())
                    })
                })
                .map(|(display, _)| display)
        })
        .collect();
    displays.sort_by_key(|a| a.to_lowercase());

    let rendered = displays
        .into_iter()
        .map(|display| {
            let trimmed = display.trim();
            let cover_url = if trimmed.is_empty() {
                None
            } else {
                Some(evo_device_audio_shared::artwork_target_url_sized(
                    "artist-name",
                    trimmed,
                    Some("small"),
                ))
            };
            json!({
                "artist":         display,
                "cover_url":      cover_url,
            })
        })
        .collect();
    Ok(rendered)
}

/// Generic-facet enumeration (genre / year).
///
/// Fetches the raw tag list, applies the post-process
/// transformation (year extraction from MPD's `date` tag),
/// deduplicates, sorts case-insensitively, and emits
/// `{<facet_key>: value}` records.
async fn enumerate_generic_facet(
    conn: &mut MpdConnection,
    tag: &'static str,
    facet_key: &'static str,
    verb_name: &'static str,
    post_process: fn(String) -> Option<String>,
) -> Result<Vec<serde_json::Value>, VerbError> {
    let raw_values = conn.list_tag(tag).await.map_err(|e| VerbError::Mpd {
        verb: verb_name.to_string(),
        reason: e.to_string(),
    })?;
    let mut seen = std::collections::HashSet::new();
    let mut processed: Vec<String> = raw_values
        .into_iter()
        .filter_map(post_process)
        .filter(|v| seen.insert(v.clone()))
        .collect();
    processed.sort_by_key(|a| a.to_lowercase());
    Ok(processed
        .into_iter()
        .map(|v| json!({ facet_key: v }))
        .collect())
}

/// Drill path for [`handle_browse_by_tag`]. Issues an MPD
/// find (or search for year) constrained by the selector,
/// renders each track via [`render_library_entry`], and
/// paginates the same envelope shape as the enumeration
/// response.
/// The tracks an album selector names now — the one identity
/// the album drill and `library.forget_album` share.
///
/// The enumeration path grouped tracks by
/// [`AlbumTile::canonical_folder`]. The selector may carry the
/// tile's `album_id` (canonical folder path, when the UI emits
/// it) or the tile's `album` display title (backward-compatible
/// path). Tiles are matched by whichever the selector value
/// equals; an optional parent artist narrows same-titled albums
/// by different artists; the tracks the tiles already carry come
/// back, deduplicated, with no second MPD roundtrip.
///
/// `Ok(None)` is no tile matching the selector at all. The
/// caller says what that means for its verb.
async fn album_tracks_for_selector(
    conn: &mut MpdConnection,
    verb_name: &'static str,
    selector: &BrowseSelector,
) -> Result<Option<Vec<MpdLibraryEntry>>, VerbError> {
    let selector_value = selector.value.trim();
    let tiles = resolve_album_tiles(conn, verb_name).await?;
    let matching: Vec<&AlbumTile> = tiles
        .iter()
        .filter(|t| {
            t.canonical_folder == selector_value
                || t.display_title.eq_ignore_ascii_case(selector_value)
        })
        .collect();
    if matching.is_empty() {
        return Ok(None);
    }
    // Optional parent-context filter: when the operator UI
    // passes a parent artist (e.g. drill from an artist tile →
    // an album under that artist), narrow the matched tiles by
    // artist fold-key so same-titled albums by different artists
    // disambiguate.
    let parent_ctx = build_parent_field(selector, verb_name)?;
    let filtered: Vec<&AlbumTile> = match &parent_ctx {
        None => matching,
        Some((field, value)) => {
            let target_key = match field {
                MpdSearchField::AlbumArtist | MpdSearchField::Artist => {
                    artist_fold_key(value)
                }
                _ => String::new(),
            };
            if target_key.is_empty() {
                matching
            } else {
                matching
                    .into_iter()
                    .filter(|t| {
                        artist_fold_key(&t.display_artist) == target_key
                    })
                    .collect()
            }
        }
    };
    let mut all: Vec<MpdLibraryEntry> = Vec::new();
    for tile in &filtered {
        all.extend(tile.tracks.iter().cloned());
    }
    Ok(Some(dedupe_entries_by_path(all)))
}

/// `library.forget_album` request payload. `album` is the
/// identity `library.browse_by_album` already drills — the
/// tile's `album_id` or its display title; `parent` the same
/// optional artist context the drill takes.
#[derive(Debug, Deserialize)]
pub(crate) struct ForgetAlbumPayload {
    pub(crate) v: u32,
    pub(crate) album: String,
    #[serde(default)]
    pub(crate) parent: Option<BrowseSelectorParent>,
}

/// `library.forget_album` — every track the album drill would
/// list now leaves the library the operator browses, through the
/// one forgotten set `library.forget_track` keeps.
///
/// The files stay on disk, the source stays, the live queue is
/// left as it is: the only MPD traffic is the read the drill
/// itself makes. A file added to the album later is not
/// forgotten — the set holds URIs, not the folder. An empty
/// identity, and an album that resolves to no track, are refused
/// before anything is forgotten.
pub(crate) async fn handle_forget_album(
    ctx: &LibraryContext,
    conn: &mut MpdConnection,
    payload: ForgetAlbumPayload,
) -> Result<serde_json::Value, VerbError> {
    check_version(payload.v, "library.forget_album")?;
    let album = payload.album.trim();
    if album.is_empty() {
        return Err(VerbError::ForgetAlbumEmpty);
    }
    let selector = BrowseSelector {
        value: album.to_string(),
        parent: payload.parent,
    };
    let tracks =
        album_tracks_for_selector(conn, "library.forget_album", &selector)
            .await?
            .ok_or_else(|| VerbError::ForgetAlbumUnknown {
                album: album.to_string(),
            })?;
    let uris: Vec<String> = tracks
        .into_iter()
        .filter_map(|e| match e {
            MpdLibraryEntry::File { path, .. } => Some(path),
            _ => None,
        })
        .collect();
    if uris.is_empty() {
        return Err(VerbError::ForgetAlbumUnknown {
            album: album.to_string(),
        });
    }
    let mut newly = 0usize;
    for uri in &uris {
        if ctx.forgotten.forget(uri).await {
            newly += 1;
        }
    }
    tracing::info!(
        plugin = PLUGIN_NAME,
        album,
        tracks = uris.len(),
        newly_forgotten = newly,
        "album forgotten"
    );
    Ok(json!({
        "v": LIBRARY_PAYLOAD_VERSION,
        "status": "ok",
        "album": album,
        "forgotten": uris,
        "newly_forgotten": newly,
        "already_forgotten": uris.len() - newly,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn drill_by_tag(
    conn: &mut MpdConnection,
    verb_name: &'static str,
    tag: &'static str,
    facet_key: &'static str,
    selector: &BrowseSelector,
    page: usize,
    page_size: usize,
    forgotten: &std::collections::BTreeSet<String>,
    hashes: &crate::artwork_hash::ArtworkHashIndex,
) -> Result<serde_json::Value, VerbError> {
    let range_start = page.saturating_mul(page_size);
    let selector_value = selector.value.trim();
    if selector_value.is_empty() {
        return Err(VerbError::Mpd {
            verb: verb_name.to_string(),
            reason: "browse selector value must be non-empty".to_string(),
        });
    }

    // Map the verb's tag string to the search-field enum.
    // year is special: MPD indexes the raw `date` tag and files
    // may be tagged `1996-05-13`; the operator picked the
    // `1996` bucket, so we substring-search rather than exact-
    // match. The map here is per-verb; unknown tag strings are
    // treated as raw protocol names to let future verbs opt in.
    let entries: Vec<crate::mpd::MpdLibraryEntry> = if tag == "date" {
        // Year drill uses MPD `search date <YYYY>` — a
        // case-insensitive substring against the `date` tag
        // only. So a file tagged `1996-05-13` matches the
        // operator's `1996` bucket, and a track titled "Party
        // like it's 1999" does NOT accidentally slip into the
        // 1999 year bucket (which `find date 1999` misses,
        // and `search any 1999` over-matches).
        conn.search(crate::mpd::MpdSearchField::Date, selector_value)
            .await
            .map_err(|e| VerbError::Mpd {
                verb: verb_name.to_string(),
                reason: e.to_string(),
            })?
    } else if tag == "albumartist" {
        // Artist facet drill.
        //
        // The enumeration path fanned multi-artist credits out
        // via [`split_artist_credit`] AND consulted per-track
        // ARTIST tags (Various-Artists fallback for Verve-style
        // compilations), so the selector may name an
        // individual whose fold-key does not equal any full raw
        // ALBUMARTIST / ARTIST tag. Match rows in both sources
        // whose split members contain the target key. Typical
        // library carries a handful of raw forms per real
        // artist across both tags; a single MPD `find` per
        // matching raw form covers every track.
        let target_key = artist_fold_key(selector_value);
        if target_key.is_empty() {
            return Err(VerbError::Mpd {
                verb: verb_name.to_string(),
                reason: "browse selector value did not fold to a match key"
                    .to_string(),
            });
        }
        let raw_albumartists =
            conn.list_tag("albumartist")
                .await
                .map_err(|e| VerbError::Mpd {
                    verb: verb_name.to_string(),
                    reason: e.to_string(),
                })?;
        let matching_albumartist: Vec<String> = raw_albumartists
            .into_iter()
            .filter(|raw| {
                split_artist_credit(raw)
                    .iter()
                    .any(|m| artist_fold_key(m) == target_key)
            })
            .collect();
        let raw_artists =
            conn.list_tag("artist").await.map_err(|e| VerbError::Mpd {
                verb: verb_name.to_string(),
                reason: e.to_string(),
            })?;
        let matching_artist: Vec<String> = raw_artists
            .into_iter()
            .filter(|raw| {
                split_artist_credit(raw)
                    .iter()
                    .any(|m| artist_fold_key(m) == target_key)
            })
            .collect();

        let parent_ctx = build_parent_field(selector, verb_name)?;
        let mut all: Vec<MpdLibraryEntry> = Vec::new();
        for raw in &matching_albumartist {
            let batch = match &parent_ctx {
                None => conn
                    .find(MpdSearchField::AlbumArtist, raw)
                    .await
                    .map_err(|e| VerbError::Mpd {
                        verb: verb_name.to_string(),
                        reason: e.to_string(),
                    })?,
                Some((field, value)) => conn
                    .find_multi(&[
                        (MpdSearchField::AlbumArtist, raw),
                        (field.clone(), value),
                    ])
                    .await
                    .map_err(|e| VerbError::Mpd {
                        verb: verb_name.to_string(),
                        reason: e.to_string(),
                    })?,
            };
            all.extend(batch);
        }
        for raw in &matching_artist {
            let batch = match &parent_ctx {
                None => conn.find(MpdSearchField::Artist, raw).await.map_err(
                    |e| VerbError::Mpd {
                        verb: verb_name.to_string(),
                        reason: e.to_string(),
                    },
                )?,
                Some((field, value)) => conn
                    .find_multi(&[
                        (MpdSearchField::Artist, raw),
                        (field.clone(), value),
                    ])
                    .await
                    .map_err(|e| VerbError::Mpd {
                        verb: verb_name.to_string(),
                        reason: e.to_string(),
                    })?,
            };
            all.extend(batch);
        }
        dedupe_entries_by_path(all)
    } else if tag == "album" {
        // Album facet drill — folder-anchored. The identity and
        // the tracks are the ones `album_tracks_for_selector`
        // resolves; `library.forget_album` uses the same.
        match album_tracks_for_selector(conn, verb_name, selector).await? {
            Some(tracks) => tracks,
            None => {
                return Err(VerbError::Mpd {
                    verb: verb_name.to_string(),
                    reason: format!(
                        "no album matched selector value {selector_value:?}"
                    ),
                });
            }
        }
    } else {
        let field = match tag {
            "artist" => MpdSearchField::Artist,
            "genre" => MpdSearchField::Genre,
            _ => {
                return Err(VerbError::Mpd {
                    verb: verb_name.to_string(),
                    reason: format!(
                        "drill on tag {tag:?} is not supported by this verb"
                    ),
                });
            }
        };
        match selector.parent.as_ref() {
            None => conn.find(field, selector_value).await.map_err(|e| {
                VerbError::Mpd {
                    verb: verb_name.to_string(),
                    reason: e.to_string(),
                }
            })?,
            Some(parent) => {
                let parent_tag = parent.tag.trim().to_ascii_lowercase();
                let parent_value = parent.value.trim();
                if parent_value.is_empty() {
                    return Err(VerbError::Mpd {
                        verb: verb_name.to_string(),
                        reason: "parent context value must be non-empty"
                            .to_string(),
                    });
                }
                let parent_field = match parent_tag.as_str() {
                    "album" => MpdSearchField::Album,
                    "albumartist" => MpdSearchField::AlbumArtist,
                    "artist" => MpdSearchField::Artist,
                    "genre" => MpdSearchField::Genre,
                    other => {
                        return Err(VerbError::Mpd {
                            verb: verb_name.to_string(),
                            reason: format!(
                                "parent tag {other:?} is not supported"
                            ),
                        });
                    }
                };
                conn.find_multi(&[
                    (field, selector_value),
                    (parent_field, parent_value),
                ])
                .await
                .map_err(|e| VerbError::Mpd {
                    verb: verb_name.to_string(),
                    reason: e.to_string(),
                })?
            }
        }
    };

    // Render the tracks in the same file-entry shape
    // handle_search_library uses so any consumer of that
    // envelope reads the drill response identically.
    let rendered: Vec<serde_json::Value> = with_artwork_hashes(
        crate::forgotten_tracks::omit_forgotten(
            entries
                .iter()
                .filter_map(|e| match e {
                    crate::mpd::MpdLibraryEntry::File { .. } => {
                        Some(render_library_entry(e, None))
                    }
                    _ => None,
                })
                .collect(),
            forgotten,
        ),
        hashes,
    );

    let (page_entries, next_page, truncated) =
        paginate(&rendered, range_start, page_size);
    Ok(json!({
        "v":         LIBRARY_PAYLOAD_VERSION,
        "facet":     facet_key,
        "select":    {
            "value":  selector.value,
            "parent": selector.parent.as_ref().map(|p| {
                json!({ "tag": p.tag, "value": p.value })
            }),
        },
        "entries":   page_entries,
        "page":      page,
        "page_size": page_size,
        "total":     rendered.len(),
        "truncated": truncated,
        "next_page": next_page,
    }))
}

/// Resolve the drill's optional parent-context selector into
/// the MPD `(field, value)` pair used by `find_multi`.
///
/// Returns `Ok(None)` when the selector has no parent. Returns
/// `Err` when the parent value is empty (an operator UI bug —
/// the parent should always name a non-empty value) or when
/// the parent tag is not a browseable dimension.
fn build_parent_field<'a>(
    selector: &'a BrowseSelector,
    verb_name: &'static str,
) -> Result<Option<(MpdSearchField, &'a str)>, VerbError> {
    let Some(parent) = selector.parent.as_ref() else {
        return Ok(None);
    };
    let parent_value = parent.value.trim();
    if parent_value.is_empty() {
        return Err(VerbError::Mpd {
            verb: verb_name.to_string(),
            reason: "parent context value must be non-empty".to_string(),
        });
    }
    let parent_tag = parent.tag.trim().to_ascii_lowercase();
    let parent_field = match parent_tag.as_str() {
        "album" => MpdSearchField::Album,
        "albumartist" => MpdSearchField::AlbumArtist,
        "artist" => MpdSearchField::Artist,
        "genre" => MpdSearchField::Genre,
        other => {
            return Err(VerbError::Mpd {
                verb: verb_name.to_string(),
                reason: format!("parent tag {other:?} is not supported"),
            });
        }
    };
    Ok(Some((parent_field, parent_value)))
}

/// Deduplicate a list of MPD library entries by their file
/// path.
///
/// The multi-source drill fetches from more than one MPD raw
/// tag form (a real artist that lands in both ALBUMARTIST and
/// per-track ARTIST tags surfaces the same track twice). The
/// order of the first occurrence is preserved so the drill's
/// output ordering is deterministic.
fn dedupe_entries_by_path(
    entries: Vec<MpdLibraryEntry>,
) -> Vec<MpdLibraryEntry> {
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut out: Vec<MpdLibraryEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        match &entry {
            MpdLibraryEntry::File { path, .. } => {
                if seen.insert(path.clone()) {
                    out.push(entry);
                }
            }
            _ => out.push(entry),
        }
    }
    out
}

/// Extract the four-character year from MPD's `date` tag,
/// tolerating any of the shapes MPD emits (`YYYY`, `YYYY-MM`,
/// `YYYY-MM-DD`). Returns `None` when the tag doesn't start
/// with four ASCII digits — the entry is dropped from the
/// facet list rather than surfaced as a garbage bucket.
pub(crate) fn year_from_mpd_date(raw: String) -> Option<String> {
    if raw.len() < 4 {
        return None;
    }
    let candidate: String = raw.chars().take(4).collect();
    if candidate.chars().all(|c| c.is_ascii_digit()) {
        Some(candidate)
    } else {
        None
    }
}

/// Identity post-process for tags that don't need transforming.
pub(crate) fn identity_post_process(raw: String) -> Option<String> {
    Some(raw)
}

pub(crate) use evo_device_audio_shared::album_name::clean_album_title;
pub(crate) use evo_device_audio_shared::artist_name::{
    artist_display_form, artist_fold_key, split_artist_credit,
};
pub(crate) use evo_device_audio_shared::folder_album::canonical_album_folder;

/// Slice a full entry list into the requested page.
///
/// Returns `(page_entries, next_page, truncated)`:
///
/// - `page_entries` — the slice for the requested `page` /
///   `page_size`. Empty when `page` is past the end.
/// - `next_page` — `Some(page+1)` when there are more
///   entries after this slice, else `None`.
/// - `truncated` — `true` iff `next_page.is_some()`. Set on
///   the envelope so the operator UI knows more is
///   available without doing the arithmetic itself.
fn paginate(
    full: &[serde_json::Value],
    range_start: usize,
    page_size: usize,
) -> (Vec<serde_json::Value>, Option<usize>, bool) {
    if range_start >= full.len() {
        return (Vec::new(), None, false);
    }
    let range_end = range_start.saturating_add(page_size).min(full.len());
    let slice = full[range_start..range_end].to_vec();
    let more = range_end < full.len();
    let next_page = if more {
        Some(range_start / page_size + 1)
    } else {
        None
    };
    (slice, next_page, more)
}

/// Compute the **database-relative path** MPD's `lsinfo` expects.
///
/// MPD's library is rooted at `music_directory`; every wire command
/// that names a path (lsinfo / find / search / listallinfo) takes
/// the path RELATIVE to that root. Passing an absolute filesystem
/// path triggers MPD's filesystem-traversal guard and refuses on
/// TCP connections — the daemon treats the request as a malicious
/// attempt to enumerate paths outside the music database.
///
/// This helper:
/// - Computes the source's mount_path RELATIVE to music_directory.
/// - Joins the operator-supplied browse `user_path` underneath.
/// - Returns the empty string for the database root case (when the
///   source mounts at music_directory itself).
/// - Refuses with [`VerbError::SourceOutsideMusicDirectory`] when
///   the source's mount_path is not under music_directory (a
///   misconfigured source — fix at registration, not at browse
///   time).
///
/// The operator-supplied path is taken as-is — separator
/// normalisation is the caller's responsibility (the browse
/// shelf's wire contract pins POSIX `/` separators).
pub(crate) fn mpd_database_relative_path(
    music_directory: &std::path::Path,
    mount_path: &std::path::Path,
    user_path: &str,
) -> Result<String, VerbError> {
    let source_relative =
        mount_path.strip_prefix(music_directory).map_err(|_| {
            VerbError::SourceOutsideMusicDirectory {
                source_id: String::new(),
                mount_path: mount_path.to_string_lossy().into_owned(),
                music_directory: music_directory.to_string_lossy().into_owned(),
            }
        })?;
    let source_relative = source_relative.to_string_lossy();
    let trimmed_user = user_path.trim_start_matches('/');
    let joined = match (source_relative.is_empty(), trimmed_user.is_empty()) {
        (true, true) => String::new(),
        (true, false) => trimmed_user.to_string(),
        (false, true) => source_relative.into_owned(),
        (false, false) => format!("{source_relative}/{trimmed_user}"),
    };
    Ok(joined)
}

/// Filesystem context threaded into [`render_library_entry`] so
/// the per-directory tile can pick the right cover URL scheme at
/// emit time (see [`pick_directory_cover_url`]).
///
/// Passed `Some(...)` from the browse + search paths, where the
/// caller already resolved the source's `mount_path` against
/// `music_directory`; `None` from the facet-drill file-only
/// filter, where directory tiles never appear.
#[derive(Clone, Copy)]
struct RenderCtx<'a> {
    /// MPD's `music_directory` — the root the DB-relative paths
    /// on every `MpdLibraryEntry` are relative to.
    music_directory: &'a std::path::Path,
}

/// Cascade the browse tile's `cover_url` through four tiers so
/// every folder shape — album, artist container, empty leaf —
/// renders meaningful art instead of a glyph:
///
/// 1. **Direct sidecar** — the browsed directory itself carries a
///    `cover.jpg` / `folder.jpg` / etc. Emit
///    `mpd-directory?value=<self>`; `artwork.local` resolves the
///    file.
/// 2. **Embedded art of representative track** — the directory
///    holds audio tracks with no sidecar file. Emit
///    `mpd-path?value=<self>/<first-track>` and re-use
///    `artwork.local`'s per-track extractor, which pulls the
///    embedded picture from the track's tags (the common case
///    for operator libraries — Adele / Phil Collins / Ed Sheeran
///    stored art inside the file). Stable-sorted first audio
///    track wins so repeat browses land on the same URL and the
///    browse cache stays coherent.
/// 3. **Representative child cover** — the directory has child
///    subdirectories and no tracks of its own. Emit the first
///    child carrying a sidecar as `mpd-directory`, or failing
///    that the first child's first track as `mpd-path` so
///    embedded art can surface. The folder shows the music it
///    contains.
///
///    This tier emits NO portrait lookup, deliberately. "Has
///    children and no files" does not mean "artist": a
///    collaboration folder, a label or series, a box set, a
///    genre bucket and the source root all share that shape.
///    Keying `artist-name` on such a basename asks a provider
///    for a person who does not exist — a guaranteed miss that
///    still spends the rate-limited budget, once per container,
///    on every first paint.
///
///    Portraits belong on the artist FACET, which is a
///    different surface keyed on the artist TAG rather than on
///    a directory name. Wrong-subject artwork on an artist tile
///    is worse than a glyph; a glyph on a folder that
///    demonstrably contains a record is worse than that
///    record's sleeve.
/// 4. **Fallback** — emit the Tier 1 URL. The resolver returns
///    `not_found` and the tile renders the honest glyph. Reached
///    for a leaf directory with no tracks, no sidecar, and no
///    children with art.
///
/// The picked URL is stored on the rendered entry which
/// [`browse_library`] caches in `browse_cache` — repeat browses
/// serve the same URL from the cache and never re-walk the
/// filesystem.
/// Ceiling on directories examined while looking for a
/// container's representative art.
///
/// The bound is on WORK, not on depth. Depth is nearly free: a
/// long narrow chain — `Artist / Album (Deluxe) / Disc 1 / ...`
/// and every box-set or archival layout that nests further —
/// costs one directory read per level, so capping depth would
/// blind the search to exactly the libraries that need it most
/// while saving nothing. Breadth is what costs, and a wide tree
/// is bounded here regardless of how deep it goes.
///
/// The search runs per directory tile during a browse paint, so
/// a pathological tree must not turn one screenful into a
/// filesystem walk. Exhausting this budget ends the descent and
/// the tile falls back to the glyph rather than stalling the
/// browse. The picked URL is then cached in `browse_cache`, so
/// the cost is paid once per folder, not once per paint.
const CONTAINER_SCAN_MAX_DIRS: usize = 512;

fn pick_directory_cover_url(
    mpd_relative_path: &str,
    music_directory: &std::path::Path,
) -> String {
    use evo_device_audio_shared::sidecar_cover;

    let abs_dir = music_directory.join(mpd_relative_path);

    // Tier 1 also accepts `artist*.*`: a container folder often
    // carries an artist portrait and no cover file, and the
    // resolver treats that as the folder's own art. The emitter
    // must agree, or the tile addresses a folder the resolver
    // would have answered for and the browse cache remembers a
    // glyph.
    if sidecar_cover::find_cover_in_directory(&abs_dir).is_some()
        || !sidecar_cover::find_artist_images_in_directory(&abs_dir).is_empty()
    {
        return evo_device_audio_shared::artwork_target_url_sized(
            "mpd-directory",
            mpd_relative_path,
            Some("small"),
        );
    }

    if let Some(track_name) =
        sidecar_cover::first_audio_file_name_in_directory(&abs_dir)
    {
        let track_relative = if mpd_relative_path.is_empty() {
            track_name
        } else {
            format!("{mpd_relative_path}/{track_name}")
        };
        return evo_device_audio_shared::artwork_target_url_sized(
            "mpd-path",
            &track_relative,
            Some("small"),
        );
    }

    // Children only: this is a container — a collaboration
    // folder, a label or series, a box set, a genre bucket, or
    // an artist directory. Show the music it contains.
    //
    // Folder browse is a file tree, and the honest picture of a
    // folder is what is inside it. That is true whether the
    // basename happens to name one artist or not, which matters
    // because "has children and no files" does NOT mean artist:
    // a multi-artist collaboration folder, a label or series
    // directory, a source root and every box set share the
    // shape. Keying a
    // portrait lookup on those strings asks a provider for a
    // person who does not exist — a guaranteed 404 that still
    // spends the rate-limited budget, once per container, on
    // every first paint of a browse.
    //
    // The artist FACET is where a portrait belongs, and it is a
    // different surface with a different key: `browse_by_artist`
    // emits `artist-name` from the tag, not from a directory
    // name. Wrong-subject artwork on an artist tile is worse
    // than a glyph; a glyph on a folder that demonstrably
    // contains a record is worse than that record's sleeve.
    //
    // Prefer a child carrying a sidecar — deterministic and
    // known-present. Only when no child has one, fall back to a
    // child's first track so embedded art can surface.
    // Descend breadth-first so the NEAREST art wins, and a
    // deluxe or multi-disc set does not defeat the search. A
    // container's child is frequently a container itself —
    // `Artist / Album (Deluxe) / Disc 1 / tracks` has no sidecar
    // and no tracks at either of the first two levels, so a
    // one-level scan finds nothing and paints a glyph on a
    // folder whose album art is plainly visible one click in.
    //
    // At each level a sidecar beats embedded art: it is the
    // album's own declared cover, and reading it costs a stat
    // rather than a tag parse. The descent is bounded by work
    // rather than by depth — see CONTAINER_SCAN_MAX_DIRS — so a
    // deeply nested library is searched to the bottom while a
    // pathologically wide one still cannot stall a browse.
    let child_relative = |rel: &str| -> String {
        if mpd_relative_path.is_empty() {
            rel.to_string()
        } else {
            format!("{mpd_relative_path}/{rel}")
        }
    };
    let mut frontier: Vec<String> =
        sidecar_cover::stable_sorted_child_dir_names(&abs_dir);
    let mut examined = frontier.len();
    while !frontier.is_empty() {
        for rel in &frontier {
            if sidecar_cover::find_cover_in_directory(&abs_dir.join(rel))
                .is_some()
            {
                return evo_device_audio_shared::artwork_target_url_sized(
                    "mpd-directory",
                    &child_relative(rel),
                    Some("small"),
                );
            }
        }
        for rel in &frontier {
            if let Some(track_name) =
                sidecar_cover::first_audio_file_name_in_directory(
                    &abs_dir.join(rel),
                )
            {
                return evo_device_audio_shared::artwork_target_url_sized(
                    "mpd-path",
                    &format!("{}/{}", child_relative(rel), track_name),
                    Some("small"),
                );
            }
        }
        if examined >= CONTAINER_SCAN_MAX_DIRS {
            break;
        }
        let mut next = Vec::new();
        'descend: for rel in &frontier {
            for name in
                sidecar_cover::stable_sorted_child_dir_names(&abs_dir.join(rel))
            {
                next.push(format!("{rel}/{name}"));
                examined += 1;
                if examined >= CONTAINER_SCAN_MAX_DIRS {
                    break 'descend;
                }
            }
        }
        frontier = next;
    }

    evo_device_audio_shared::artwork_target_url_sized(
        "mpd-directory",
        mpd_relative_path,
        Some("small"),
    )
}

/// Stamp `artwork_hash` on every file row that has a scan-time
/// local hash. Directory rows are left alone: their tile art is
/// chosen by `pick_directory_cover_url`, not by an album folder.
fn with_artwork_hashes(
    mut rows: Vec<serde_json::Value>,
    hashes: &crate::artwork_hash::ArtworkHashIndex,
) -> Vec<serde_json::Value> {
    for row in &mut rows {
        if row.get("kind").and_then(|k| k.as_str()) != Some("file") {
            continue;
        }
        let hash = row
            .get("uri")
            .and_then(|u| u.as_str())
            .and_then(|uri| hashes.hash_for_path(uri));
        crate::artwork_hash::attach(row, hash);
    }
    rows
}

fn render_library_entry(
    entry: &MpdLibraryEntry,
    ctx: Option<RenderCtx<'_>>,
) -> serde_json::Value {
    match entry {
        MpdLibraryEntry::Directory { path, .. } => {
            let name = path.rsplit('/').next().unwrap_or(path).to_string();
            // Folder-cover surface: emit a `cover_url` that the
            // framework artwork endpoint resolves via the
            // cascade in `pick_directory_cover_url` — direct
            // sidecar → own track's embedded art →
            // representative child cover → honest glyph. It
            // never emits a portrait lookup: a folder is a
            // container, and portraits belong on the artist
            // facet. When the caller cannot supply filesystem
            // context (facet-drill file-only render —
            // directories never appear there in practice), we
            // fall back to the Tier 1 URL only.
            let cover_url = match ctx {
                Some(ctx) => {
                    pick_directory_cover_url(path, ctx.music_directory)
                }
                None => evo_device_audio_shared::artwork_target_url_sized(
                    "mpd-directory",
                    path,
                    Some("small"),
                ),
            };
            json!({
                "kind":      "directory",
                "name":      name,
                "uri":       path,
                "cover_url": cover_url,
            })
        }
        MpdLibraryEntry::Playlist { path, .. } => {
            let name = path.rsplit('/').next().unwrap_or(path).to_string();
            json!({
                "kind": "playlist",
                "name": name,
                "uri":  path,
            })
        }
        MpdLibraryEntry::File {
            path,
            title,
            artist,
            album,
            duration,
            classical,
            ..
        } => {
            let name = path.rsplit('/').next().unwrap_or(path).to_string();
            json!({
                "kind":            "file",
                "name":            name,
                "uri":             path,
                "title":           title,
                "artist":          artist,
                "album":           album,
                "duration_ms":     duration.map(|d| d.as_millis() as u64),
                // available defaults to true at browse time; the
                // skip-traversal / queue path consults the sticker
                // for authoritative checks during play.
                "available":       true,
                "artwork_url":     evo_device_audio_shared::artwork_target_url_for_track_sized(
                    path,
                    artist.as_deref(),
                    album.as_deref(),
                    // Search / drill list rows render at tile
                    // scale; request the `small` variant so N
                    // rows do not each pull a full-size original.
                    Some("small"),
                ),
                "composer":        classical.composer,
                "composer_sort":   classical.composer_sort,
                "conductor":       classical.conductor,
                "ensemble":        classical.ensemble,
                "performer":       classical.performer,
                "work":            classical.work,
                "work_sort":       classical.work_sort,
                "movement":        classical.movement,
                "movement_number": classical.movement_number,
                "original_date":   classical.original_date,
                "recording_date":  classical.recording_date,
                "label":           classical.label,
                "medium":          classical.medium,
            })
        }
    }
}

/// Where a source's hits sit in the one list: the local library
/// first, then USB and NAS, then DLNA, then cloud.
fn source_rank(kind: &SourceKind) -> u8 {
    match kind {
        SourceKind::LocalInternal => 0,
        SourceKind::LocalUsb { .. }
        | SourceKind::NetworkNasSmb { .. }
        | SourceKind::NetworkNasNfs { .. } => 1,
        SourceKind::NetworkDlna { .. } => 2,
        SourceKind::CloudGdrive { .. } | SourceKind::CloudOnedrive { .. } => 3,
    }
}

/// Whether a DLNA entry matches the query: its name, title, artist
/// or album contains it, case-insensitively.
pub(crate) fn dlna_entry_matches(
    entry: &serde_json::Value,
    query_lower: &str,
) -> bool {
    ["name", "title", "artist", "album"].iter().any(|k| {
        entry
            .get(k)
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.to_lowercase().contains(query_lower))
    })
}

/// How well one hit matches the query, 0 to 100. The best match
/// wins: the title equal to the query 100, starting with it 80,
/// containing it 60; then the artist 40, the album 30, the file's
/// own name 20. A hit that matched on some other tag scores 0 and
/// is still in the list, after those that matched on these.
///
/// A DLNA item has no file name: its `name` is its title.
fn search_score(item: &serde_json::Value, query_lower: &str) -> u32 {
    let q = query_lower.trim();
    if q.is_empty() {
        return 0;
    }
    let field = |k: &str| {
        item.get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.to_lowercase())
    };
    let uri = item.get("uri").and_then(|v| v.as_str()).unwrap_or("");
    let is_dlna = uri.starts_with("dlna:");
    let title =
        field("title").or_else(|| if is_dlna { field("name") } else { None });
    if let Some(t) = &title {
        let t = t.trim();
        if t == q {
            return 100;
        }
        if t.starts_with(q) {
            return 80;
        }
        if t.contains(q) {
            return 60;
        }
    }
    if field("artist").is_some_and(|a| a.contains(q)) {
        return 40;
    }
    if field("album").is_some_and(|a| a.contains(q)) {
        return 30;
    }
    let leaf = if is_dlna {
        None
    } else {
        uri.rsplit('/').next().map(|s| s.to_lowercase())
    };
    if leaf.is_some_and(|l| l.contains(q)) {
        return 20;
    }
    0
}

/// `library.search_library` — one query, one ranked list.
///
/// Every hit is stamped once with the source it came from. MPD is
/// searched once for all the sources it serves — local, USB, NAS —
/// and each hit is resolved to its source by the mount it lies
/// under. An online DLNA source is searched through the browse
/// this plugin already uses. A cloud source has no search client
/// here: it is named in `stale_sources`, not skipped and not
/// filled with invented hits. A source that was asked and failed,
/// or whose DLNA walk was cut short, is named there too.
///
/// Order: by how well the hit matches the query ([`search_score`]),
/// best first; hits that match alike stay in source order: the
/// local library, then USB and NAS, then DLNA, then cloud; two
/// sources of the same rank by source id; within one source, that
/// source's own order. The list is cut after it is ranked. A
/// forgotten track is omitted.
/// An offline or retired source stays out, as before.
pub(crate) async fn handle_search_library(
    ctx: &LibraryContext,
    conn: &mut MpdConnection,
    payload: SearchLibraryPayload,
) -> Result<serde_json::Value, VerbError> {
    check_version(payload.v, "library.search_library")?;
    let max_results = payload.max_results.min(SEARCH_MAX_RESULTS_CAP) as usize;
    let mut snapshot = ctx.registry.snapshot().await;
    // The registry hands records back in no particular order; the
    // list's order must be one order, so ties within a rank go by
    // source id.
    snapshot.sort_by(|a, b| {
        source_rank(&a.kind)
            .cmp(&source_rank(&b.kind))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut stale_sources: Vec<String> = Vec::new();

    // Which sources are in play.
    let mut mpd_backed: Vec<&SourceRecord> = Vec::new();
    let mut dlna: Vec<(&SourceRecord, String)> = Vec::new();
    for record in &snapshot {
        if let Some(ids) = &payload.source_ids {
            if !ids.contains(&record.id) {
                continue;
            }
        }
        if matches!(
            record.state,
            SourceState::Offline { .. } | SourceState::Retired
        ) {
            if payload.include_offline {
                stale_sources.push(record.id.clone());
            }
            continue;
        }
        match &record.kind {
            SourceKind::NetworkDlna { service_id, .. } => {
                dlna.push((record, service_id.clone()));
            }
            SourceKind::CloudGdrive { .. }
            | SourceKind::CloudOnedrive { .. } => {
                // No cloud search client in this plugin: named,
                // not skipped, not invented.
                stale_sources.push(record.id.clone());
            }
            _ => mpd_backed.push(record),
        }
    }

    // What the operator has forgotten, once for this answer. It
    // applies to every hit by the URI the hit carries — a library
    // path from MPD, a `dlna:` identity from a DLNA source.
    let forgotten = ctx.forgotten.snapshot().await;

    // One MPD search for everything MPD serves, each hit stamped
    // with the source whose mount it lies under.
    let mut by_source: HashMap<Option<String>, Vec<serde_json::Value>> =
        HashMap::new();
    if !mpd_backed.is_empty() {
        let entries = conn
            .search(MpdSearchField::Any, &payload.query)
            .await
            .map_err(|e| VerbError::Mpd {
                verb: "search_library".to_string(),
                reason: e.to_string(),
            })?;
        let render_ctx = RenderCtx {
            music_directory: &ctx.music_directory,
        };
        let in_play: std::collections::HashSet<&str> =
            mpd_backed.iter().map(|r| r.id.as_str()).collect();
        for e in entries {
            let MpdLibraryEntry::File { path, .. } = &e else {
                continue;
            };
            // A forgotten track is not a result.
            if forgotten.contains(path) {
                continue;
            }
            let source_id = crate::queue::resolve_source(
                &ctx.music_directory,
                path,
                &ctx.registry,
            )
            .await;
            // A hit under a source that is not in play — filtered
            // out, offline — is not a result either. One under no
            // registered source is kept, stamped with no source.
            if let Some(id) = source_id.as_deref() {
                if !in_play.contains(id) {
                    continue;
                }
            }
            let mut item = render_library_entry(&e, Some(render_ctx));
            crate::artwork_hash::attach(
                &mut item,
                ctx.artwork_hashes.hash_for_path(path),
            );
            item.as_object_mut().unwrap().insert(
                "source_id".to_string(),
                source_id
                    .clone()
                    .map(serde_json::Value::String)
                    .unwrap_or(serde_json::Value::Null),
            );
            by_source.entry(source_id).or_default().push(item);
        }
    }

    // DLNA, through the index.
    let query_lower = payload.query.to_lowercase();
    for (record, _service_id) in &dlna {
        // The index, never a walk: a query does not wait on a media
        // server. A source with no index yet is named stale and the
        // worker is asked for one; one with a partial index is
        // searched and named stale as well.
        let hits = match ctx
            .dlna_index
            .search(&record.id, |item| dlna_entry_matches(item, &query_lower))
            .await
        {
            Some(answer) => {
                if !answer.complete {
                    stale_sources.push(record.id.clone());
                }
                answer.hits
            }
            None => {
                ctx.dlna_index.request();
                stale_sources.push(record.id.clone());
                continue;
            }
        };
        // A forgotten DLNA track is not a result either: the same
        // set, matched on the `dlna:` identity the hit carries.
        let stamped: Vec<serde_json::Value> =
            crate::forgotten_tracks::omit_forgotten(hits, &forgotten)
                .into_iter()
                .map(|mut h| {
                    h.as_object_mut().unwrap().insert(
                        "source_id".to_string(),
                        serde_json::Value::String(record.id.clone()),
                    );
                    h
                })
                .collect();
        by_source
            .entry(Some(record.id.clone()))
            .or_default()
            .extend(stamped);
    }

    // The one list: by rank, then source id, then the source's
    // own order; hits under no source after the local library.
    let mut results: Vec<serde_json::Value> = Vec::new();
    for record in &snapshot {
        if let Some(hits) = by_source.remove(&Some(record.id.clone())) {
            results.extend(hits);
        }
        if record.kind == SourceKind::LocalInternal {
            if let Some(hits) = by_source.remove(&None) {
                results.extend(hits);
            }
        }
    }
    if let Some(hits) = by_source.remove(&None) {
        results.extend(hits);
    }
    // Rank by how well each hit matches. The sort is stable, so hits
    // that score alike stay in the source order built above: local,
    // then USB and NAS, then DLNA, then cloud. The cut comes after.
    let q = payload.query.trim().to_lowercase();
    results.sort_by_key(|r| std::cmp::Reverse(search_score(r, &q)));
    let truncated = results.len() > max_results;
    results.truncate(max_results);
    Ok(json!({
        "v":             LIBRARY_PAYLOAD_VERSION,
        "results":       results,
        "truncated":     truncated,
        "stale_sources": stale_sources,
    }))
}

/// Ensure the canonical local-internal source is present in
/// the registry. Called by the integration commit at plugin
/// load — registers from MPD's resolved music_directory when
/// the registry doesn't already carry it (cold-start case).
pub(crate) async fn ensure_local_internal_registered(
    ctx: &LibraryContext,
) -> Result<(), VerbError> {
    if ctx.registry.get(LOCAL_INTERNAL_SOURCE_ID).await.is_some() {
        return Ok(());
    }
    let record = make_local_internal_record(&ctx.music_directory);
    ctx.registry
        .register(record)
        .await
        .map_err(|e| VerbError::Register {
            reason: e.to_string(),
        })?;
    let _ = ctx.registry.persist().await;
    Ok(())
}

/// Warm-start rehydration of the library subjects from MPD.
///
/// Called by `ShelfBundle::init` after `announce_subjects` to
/// replace the registry-snapshot-only zero envelope with the
/// real MPD database state. Reads MPD's `stats` for the floor-
/// source track total + last-scan timestamp, mirrors them onto
/// the `local-internal` registry record via `update_track_counts`,
/// then re-publishes both `audio_library_sources` and
/// `audio_library_state`.
///
/// Best-effort: any MPD error logs a warning and returns
/// without panicking. The plugin's later course-correct verbs
/// (`update_source` / `probe_source`) re-establish the counts
/// on operator command.
pub(crate) async fn rehydrate_from_mpd(
    ctx: &LibraryContext,
    conn: &mut crate::mpd::MpdConnection,
) {
    let stats = match conn.stats().await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                "library rehydrate: mpd stats failed; library counts \
                 will stay at zero until next scan"
            );
            return;
        }
    };
    // `available` count derives from the evo:available sticker
    // when the reconciler is up to date; on cold-start the sticker
    // set is empty so we mirror the total as the available count
    // (best-faith starting point) and the reconciler corrects it
    // shortly. The wider contract is that the counts always
    // reflect MPD truth, not a frozen snapshot.
    let last_scan_ms = stats.db_update_unix_s.map(|s| s * 1000);
    if let Err(e) = ctx
        .registry
        .apply_track_counts_with_scan_time(
            LOCAL_INTERNAL_SOURCE_ID,
            stats.songs,
            stats.songs,
            last_scan_ms,
        )
        .await
    {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "library rehydrate: registry apply_track_counts_with_scan_time failed"
        );
        return;
    }
    // Persist so the wire truth survives the next boot. Without
    // this, `sources.toml` keeps its stale track_count from the
    // last persist point — a wipe that empties the music
    // plane would still show thousands of ghost tracks on the
    // next start, because the in-memory apply above never
    // reached disk.
    if let Err(e) = ctx.registry.persist().await {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "library rehydrate: registry persist after MPD-stats \
             apply failed; next boot may reload stale track_count"
        );
    }
    // Compute the works aggregate from MPD's full database
    // walk so the library_state counters + the
    // library.list_works / library.get_work_recordings verb
    // surfaces have a populated cache from the first publish.
    recompute_works_aggregate(ctx, conn).await;
    refresh_artwork_hashes(ctx, conn).await;
    publish_subjects(ctx).await;
}

/// Start the scan-time artwork hash pass: list the library's
/// albums now, then ask the local art tier about them on a task
/// of its own. The listing is the only work on the scan event's
/// clock; the asking is not.
pub(crate) async fn refresh_artwork_hashes(
    ctx: &LibraryContext,
    conn: &mut crate::mpd::MpdConnection,
) {
    let Some(dispatcher) = ctx.shelf_dispatcher.clone() else {
        return;
    };
    let index = ctx.artwork_hashes.clone();
    if !index.begin_pass() {
        return;
    }
    let tiles = match resolve_album_tiles(conn, "artwork_hash_pass").await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                "artwork hash pass: could not list albums; skipped"
            );
            index.finish_pass();
            return;
        }
    };
    let albums = pass_albums(&tiles);
    let ask_all = index.take_first_pass();
    let gate = ctx.scan_gate.clone();
    tokio::spawn(async move {
        let listed = albums.len();
        let report = index
            .run_with_retry(
                Some(albums),
                || {
                    let gate = gate.clone();
                    async move {
                        let (endpoint, timeouts) = gate.mpd()?;
                        let mut conn =
                            crate::mpd::MpdConnection::connect_with_timeouts(
                                endpoint, timeouts,
                            )
                            .await
                            .ok()?;
                        resolve_album_tiles(&mut conn, "artwork_hash_pass")
                            .await
                            .ok()
                            .map(|t| pass_albums(&t))
                    }
                },
                dispatcher.as_ref(),
                ask_all,
                &crate::artwork_hash::RETRY_SCHEDULE,
            )
            .await;
        tracing::info!(
            plugin = PLUGIN_NAME,
            albums = listed,
            asked = report.asked,
            hashed = report.hashed,
            no_local_art = report.no_art,
            failed = report.failed,
            abandoned = report.abandoned,
            "artwork hash pass finished (local art tier only)"
        );
        index.finish_pass();
    });
}

/// The albums a hash pass asks about, from the facet tiles.
fn pass_albums(tiles: &[AlbumTile]) -> Vec<crate::artwork_hash::PassAlbum> {
    tiles
        .iter()
        .map(|t| crate::artwork_hash::PassAlbum {
            folder: t.canonical_folder.clone(),
            representative_path: t.representative_track_path.clone(),
            track_count: t.tracks.len(),
        })
        .collect()
}

/// Walk MPD's full database via `listallinfo` and compute the
/// works aggregate (works list + per-work recordings + classical
/// counters). Stores the result in
/// [`LibraryContext::works_aggregate`] so the verb handlers and
/// the library_state envelope read from a shared cache. Called
/// on warm-start rehydration AND on every `Database` / `Update`
/// idle event (the idle observer dispatches it).
///
/// Best-effort: listallinfo failure logs and leaves the cache
/// unchanged. A cache that previously held a populated
/// aggregate stays populated; a fresh-start cache stays `None`
/// so the wire reports counters as JSON `null` per the
/// truth-or-null contract.
pub(crate) async fn recompute_works_aggregate(
    ctx: &LibraryContext,
    conn: &mut crate::mpd::MpdConnection,
) {
    let entries = match conn.listallinfo("").await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                "works aggregate refresh: mpd listallinfo failed; \
                 keeping prior cache"
            );
            return;
        }
    };
    // Resolve source_id per track using the same prefix-walk
    // the queue / favourites / playlist surfaces use.
    let music_dir = ctx.music_directory.clone();
    let registry = ctx.registry.clone();
    // Take a registry snapshot once; the resolver closure walks
    // it without touching the lock on every track.
    let snapshot = registry.snapshot().await;
    let source_id_for_path = |rel: &str| -> Option<String> {
        let abs = music_dir.join(rel);
        snapshot
            .iter()
            .find(|r| abs.starts_with(&r.mount_path))
            .map(|r| r.id.clone())
    };
    let aggregate = crate::works::aggregate(&entries, source_id_for_path);
    tracing::info!(
        plugin = PLUGIN_NAME,
        works = aggregate.works.len(),
        distinct_works = aggregate.counters.distinct_works.unwrap_or(0),
        works_with_multiple_recordings = aggregate
            .counters
            .works_with_multiple_recordings
            .unwrap_or(0),
        total_tracks_with_composer =
            aggregate.counters.total_tracks_with_composer.unwrap_or(0),
        "works aggregate refreshed"
    );
    let mut g = ctx.works_aggregate.lock().await;
    *g = Some(aggregate);
}

// ----- Works browse verb handlers (Section B) -----

#[derive(Debug, Deserialize)]
pub(crate) struct ListWorksPayload {
    pub(crate) v: u32,
    /// Optional filter — only works appearing under this
    /// source_id. None matches every source.
    #[serde(default)]
    pub(crate) source_id: Option<String>,
    /// Optional substring filter on composer (case-insensitive).
    /// None matches every composer.
    #[serde(default)]
    pub(crate) composer: Option<String>,
    /// Optional sort order. "name" sorts by work name; "composer"
    /// (default) sorts by composer then name; "recording_count"
    /// sorts by recording count descending then composer + name.
    #[serde(default)]
    pub(crate) sort: Option<String>,
}

pub(crate) async fn handle_list_works(
    ctx: &LibraryContext,
    payload: ListWorksPayload,
) -> Result<serde_json::Value, VerbError> {
    check_version(payload.v, "library.list_works")?;
    let aggregate = {
        let g = ctx.works_aggregate.lock().await;
        g.as_ref().cloned()
    };
    let aggregate = match aggregate {
        Some(a) => a,
        None => {
            // Not yet computed — return an empty list with
            // total: 0. UI distinguishes "no scan yet" via the
            // library_state counters (which carry null for
            // unknown).
            return Ok(json!({
                "v":     LIBRARY_PAYLOAD_VERSION,
                "works": Vec::<serde_json::Value>::new(),
                "total": 0,
            }));
        }
    };
    let mut works: Vec<&crate::works::WorkSummary> =
        aggregate.works.iter().collect();
    // Apply source_id filter.
    if let Some(sid) = payload.source_id.as_deref() {
        works.retain(|w| w.sources.iter().any(|s| s == sid));
    }
    // Apply composer substring filter (case-insensitive).
    if let Some(needle) = payload.composer.as_deref() {
        let needle_lower = needle.to_lowercase();
        works.retain(|w| match w.composer.as_deref() {
            Some(c) => c.to_lowercase().contains(&needle_lower),
            None => false,
        });
    }
    // Sort order. Default is "composer" (already the aggregate's
    // baseline ordering).
    match payload.sort.as_deref() {
        Some("name") => works.sort_by(|a, b| a.name.cmp(&b.name)),
        Some("recording_count") => works.sort_by(|a, b| {
            b.recording_count.cmp(&a.recording_count).then_with(|| {
                a.composer
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.composer.as_deref().unwrap_or(""))
            })
        }),
        _ => {} // baseline order already by composer then name
    }
    let rendered: Vec<serde_json::Value> = works
        .iter()
        .map(|w| {
            json!({
                "work_id":          w.work_id,
                "name":             w.name,
                "composer":         w.composer,
                "recording_count":  w.recording_count,
                "sources":          w.sources,
            })
        })
        .collect();
    let total = rendered.len();
    Ok(json!({
        "v":     LIBRARY_PAYLOAD_VERSION,
        "works": rendered,
        "total": total,
    }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct GetWorkRecordingsPayload {
    pub(crate) v: u32,
    pub(crate) work_id: String,
    /// Optional source_id filter — only recordings whose tracks
    /// resolve under this source.
    #[serde(default)]
    pub(crate) source_id: Option<String>,
}

pub(crate) async fn handle_get_work_recordings(
    ctx: &LibraryContext,
    payload: GetWorkRecordingsPayload,
) -> Result<serde_json::Value, VerbError> {
    check_version(payload.v, "library.get_work_recordings")?;
    let aggregate = {
        let g = ctx.works_aggregate.lock().await;
        g.as_ref().cloned()
    };
    let aggregate = match aggregate {
        Some(a) => a,
        None => {
            // Not yet computed — refuse with a structured
            // error rather than fabricating an empty
            // recordings list (the consumer cannot
            // distinguish "scan didn't run" from "work has
            // no recordings"). The library_state envelope
            // carries the counters as null so the UI can
            // gate this verb on the counters being Some.
            return Err(VerbError::WorkAggregateNotReady);
        }
    };
    let summary = aggregate
        .works
        .iter()
        .find(|w| w.work_id == payload.work_id)
        .cloned();
    let summary = match summary {
        Some(s) => s,
        None => {
            return Err(VerbError::UnknownWork {
                work_id: payload.work_id,
            });
        }
    };
    let mut recordings: Vec<crate::works::WorkRecording> = aggregate
        .recordings_by_work
        .get(&payload.work_id)
        .cloned()
        .unwrap_or_default();
    if let Some(sid) = payload.source_id.as_deref() {
        // Filter recordings whose first track resolves under
        // the filter source. The source map was applied during
        // aggregation so a recording's source comes from the
        // parent work's resolved sources. Soft filter — drop
        // recordings whose work doesn't list the source.
        if !summary.sources.iter().any(|s| s == sid) {
            recordings.clear();
        }
    }
    let rendered: Vec<serde_json::Value> = recordings
        .iter()
        .map(|r| {
            json!({
                "recording_id":      r.recording_id,
                "conductor":         r.conductor,
                "ensemble":          r.ensemble,
                "performer":         r.performer,
                "original_date":     r.original_date,
                "recording_date":    r.recording_date,
                "label":             r.label,
                "medium":            r.medium,
                "album_uri":         r.album_uri,
                "track_uris":        r.track_uris,
                "total_duration_ms": r.total_duration_ms,
            })
        })
        .collect();
    Ok(json!({
        "v":          LIBRARY_PAYLOAD_VERSION,
        "work_id":    summary.work_id,
        "name":       summary.name,
        "composer":   summary.composer,
        "recordings": rendered,
    }))
}

// ----- tests -----

#[cfg(test)]
mod tests {
    use super::*;

    struct NullAnn;
    impl SubjectAnnouncer for NullAnn {
        fn announce<'a>(
            &'a self,
            _a: SubjectAnnouncement,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            (),
                            evo_plugin_sdk::contract::ReportError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(()) })
        }
        fn retract<'a>(
            &'a self,
            _addressing: ExternalAddressing,
            _reason: Option<String>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            (),
                            evo_plugin_sdk::contract::ReportError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(()) })
        }
        fn update_state<'a>(
            &'a self,
            _addressing: ExternalAddressing,
            _state: serde_json::Value,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            (),
                            evo_plugin_sdk::contract::ReportError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(()) })
        }
    }

    fn ctx() -> LibraryContext {
        LibraryContext::new(
            PathBuf::from("/var/lib/evo/music"),
            SourceRegistry::new(),
            Arc::new(NullAnn),
            None,
        )
    }

    /// Records which peer-shelf verbs were dispatched.
    #[derive(Default)]
    struct RecordingDispatcher {
        seen: std::sync::Mutex<Vec<(String, String)>>,
    }

    impl RecordingDispatcher {
        fn seen(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|(verb, _)| verb.clone())
                .collect()
        }

        fn last_payload(&self, verb: &str) -> Option<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(v, _)| v == verb)
                .map(|(_, payload)| payload.clone())
        }
    }

    impl ShelfRequestDispatcher for RecordingDispatcher {
        fn dispatch<'a>(
            &'a self,
            _shelf: &'a str,
            request_type: &'a str,
            payload: Vec<u8>,
            _instance_id: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<u8>,
                            evo_plugin_sdk::contract::ShelfDispatchError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let body = String::from_utf8_lossy(&payload).into_owned();
            self.seen
                .lock()
                .unwrap()
                .push((request_type.to_string(), body));
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn ctx_with_dispatcher(d: Arc<RecordingDispatcher>) -> LibraryContext {
        LibraryContext::new(
            PathBuf::from("/var/lib/evo/music"),
            SourceRegistry::new(),
            Arc::new(NullAnn),
            Some(d as Arc<dyn ShelfRequestDispatcher>),
        )
    }

    async fn mock_conn() -> MpdConnection {
        use crate::playback_supervisor::test_mock::{
            short_timeouts, spawn_mock_mpd, ConnBehaviour,
        };
        let (endpoint, _mock) =
            spawn_mock_mpd(vec![ConnBehaviour::Standard]).await;
        MpdConnection::connect_with_timeouts(endpoint, short_timeouts())
            .await
            .unwrap()
    }

    /// A queue context over the same registry the library
    /// context holds, so a queue item under a registered mount
    /// resolves to that source the way it does in the process.
    fn queue_ctx_for(ctx: &LibraryContext) -> crate::queue::QueueContext {
        let disposition = crate::disposition_emitter::DispositionEmitter::new(
            Arc::new(NullAnn) as Arc<dyn SubjectAnnouncer>,
        );
        let skip = crate::skip_traversal::SkipTraversal::new(
            ctx.registry.clone(),
            disposition,
        );
        crate::queue::QueueContext::new(
            ctx.music_directory.clone(),
            ctx.registry.clone(),
            Arc::new(NullAnn),
            skip,
            None,
            crate::mute_cell::MuteCell::new(),
            crate::album_shuffle::ShuffleModeCell::new(),
        )
    }

    /// Connect to a mock serving one live operator queue and
    /// hand back the connection plus the command log.
    async fn live_queue_conn(
        items: Vec<(u32, String)>,
        playing: Option<u32>,
    ) -> (MpdConnection, Arc<std::sync::Mutex<Vec<String>>>) {
        use crate::playback_supervisor::test_mock::{
            short_timeouts, spawn_mock_mpd, ConnBehaviour,
        };
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (endpoint, _mock) =
            spawn_mock_mpd(vec![ConnBehaviour::LiveQueue {
                commands: Arc::clone(&commands),
                items,
                playing,
            }])
            .await;
        let conn =
            MpdConnection::connect_with_timeouts(endpoint, short_timeouts())
                .await
                .unwrap();
        (conn, commands)
    }

    /// What `playlistinfo` would answer now — the mock's queue
    /// after whatever the call under test did to it.
    async fn remaining_queue(conn: &mut MpdConnection) -> Vec<String> {
        conn.playlistinfo()
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.file_path)
            .collect()
    }

    fn usb_record(id: &str, leaf: &str) -> SourceRecord {
        SourceRecord {
            id: id.to_string(),
            display_name: id.to_string(),
            kind: SourceKind::LocalUsb {
                device_node: "/dev/disk/by-uuid/test".to_string(),
                label: "STICK".to_string(),
            },
            mount_path: PathBuf::from(format!("/var/lib/evo/music/USB/{leaf}")),
            mpd_storage_name: None,
            state: SourceState::Online,
            last_seen_online_at_ms: None,
            probe_cadence_ms: 60_000,
            scan_policy: ScanPolicy::EagerIncremental {
                on_online: true,
                on_mount_event: false,
            },
            track_count: 1513,
            track_count_available: 1513,
            last_scan_at_ms: None,
        }
    }

    #[tokio::test]
    async fn removing_a_usb_source_hands_over_then_drops_the_row() {
        // The operator's Remove arrives with the scrub flag
        // false. USB owns the volume. This same call then
        // scrubs and drops — USB must not dispatch back into
        // this OOP process.
        use crate::playback_supervisor::test_mock::{
            short_timeouts, spawn_mock_mpd, ConnBehaviour,
        };
        let (endpoint, _mock) =
            spawn_mock_mpd(vec![ConnBehaviour::PrunesAfterUpdate {
                internal: vec![
                    "INTERNAL/a.flac".to_string(),
                    "INTERNAL/b.flac".to_string(),
                ],
                usb: vec![
                    "USB/MUSIC/x.flac".to_string(),
                    "USB/MUSIC/y.flac".to_string(),
                    "USB/MUSIC/z.flac".to_string(),
                ],
                in_flight_polls: 2,
            }])
            .await;
        let mut conn =
            MpdConnection::connect_with_timeouts(endpoint, short_timeouts())
                .await
                .unwrap();

        let d = Arc::new(RecordingDispatcher::default());
        let ctx = ctx_with_dispatcher(Arc::clone(&d));
        let mut floor = usb_record(LOCAL_INTERNAL_SOURCE_ID, "unused");
        floor.kind = SourceKind::LocalInternal;
        floor.mount_path = PathBuf::from("/var/lib/evo/music");
        ctx.registry.register(floor).await.unwrap();
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RemoveSourcePayload {
                v: LIBRARY_PAYLOAD_VERSION,
                source_id: "usb-audio".to_string(),
                scrub_mpd_entries: false,
                consumer_stop: false,
            },
        )
        .await
        .unwrap();

        assert_eq!(d.seen(), vec!["storage.usb.safe_remove".to_string()]);
        let handed = d
            .last_payload("storage.usb.safe_remove")
            .expect("handover payload");
        assert!(
            handed.contains("\"library_source_id\":\"usb-audio\"")
                || handed.contains("\"library_source_id\": \"usb-audio\""),
            "glass source id must ride safe_remove: {handed}"
        );
        assert!(
            handed.contains("\"retract_library\":false")
                || handed.contains("\"retract_library\": false"),
            "USB must not re-enter this shelf: {handed}"
        );
        assert!(
            ctx.registry.get("usb-audio").await.is_none(),
            "this call drops the row after the volume is gone",
        );
        let floor = ctx.registry.get(LOCAL_INTERNAL_SOURCE_ID).await.unwrap();
        assert_eq!(
            floor.track_count, 2,
            "the floor must lose the three songs that left with the stick"
        );
    }

    #[tokio::test]
    async fn the_floor_is_recounted_only_after_the_prune_has_run() {
        // `update` ACKs a queued job; MPD holds every USB row
        // until it finishes. The floor must be counted from the
        // pruned database, so INTERNAL survives and the stick's
        // songs do not.
        use crate::playback_supervisor::test_mock::{
            short_timeouts, spawn_mock_mpd, ConnBehaviour,
        };
        let (endpoint, _mock) =
            spawn_mock_mpd(vec![ConnBehaviour::PrunesAfterUpdate {
                internal: vec![
                    "INTERNAL/a.flac".to_string(),
                    "INTERNAL/b.flac".to_string(),
                ],
                usb: vec![
                    "USB/MUSIC/x.flac".to_string(),
                    "USB/MUSIC/y.flac".to_string(),
                    "USB/MUSIC/z.flac".to_string(),
                ],
                in_flight_polls: 2,
            }])
            .await;
        let mut conn =
            MpdConnection::connect_with_timeouts(endpoint, short_timeouts())
                .await
                .unwrap();

        let d = Arc::new(RecordingDispatcher::default());
        let ctx = ctx_with_dispatcher(Arc::clone(&d));
        let mut floor = usb_record(LOCAL_INTERNAL_SOURCE_ID, "unused");
        floor.kind = SourceKind::LocalInternal;
        floor.mount_path = PathBuf::from("/var/lib/evo/music");
        ctx.registry.register(floor).await.unwrap();
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RemoveSourcePayload {
                v: LIBRARY_PAYLOAD_VERSION,
                source_id: "usb-audio".to_string(),
                scrub_mpd_entries: true,
                consumer_stop: false,
            },
        )
        .await
        .unwrap();

        assert!(
            d.seen().is_empty(),
            "the scrub call must not dispatch safe_remove back",
        );
        assert!(ctx.registry.get("usb-audio").await.is_none());

        let floor = ctx.registry.get(LOCAL_INTERNAL_SOURCE_ID).await.unwrap();
        assert_eq!(
            floor.track_count, 2,
            "the floor must carry the two INTERNAL songs and neither of \
             the three that left with the stick — counted after the prune, \
             not on the update ACK",
        );
    }

    #[tokio::test]
    async fn a_rename_scrub_prunes_the_old_name_from_the_floor() {
        // Rename remounts under a new id. The old path is already
        // gone from the filesystem when this call runs. Scrub
        // must prune that name so Local library is INTERNAL
        // plus the new name once, not the old name stacked
        // under it. The volume is not handed to safe_remove.
        use crate::playback_supervisor::test_mock::{
            short_timeouts, spawn_mock_mpd, ConnBehaviour,
        };
        let (endpoint, _mock) =
            spawn_mock_mpd(vec![ConnBehaviour::PrunesAfterUpdate {
                internal: vec![
                    "INTERNAL/a.flac".to_string(),
                    "INTERNAL/b.flac".to_string(),
                ],
                usb: vec![
                    "USB/MUSIC/x.flac".to_string(),
                    "USB/MUSIC/y.flac".to_string(),
                    "USB/MUSIC/z.flac".to_string(),
                ],
                in_flight_polls: 2,
            }])
            .await;
        let mut conn =
            MpdConnection::connect_with_timeouts(endpoint, short_timeouts())
                .await
                .unwrap();

        let d = Arc::new(RecordingDispatcher::default());
        let ctx = ctx_with_dispatcher(Arc::clone(&d));
        let mut floor = usb_record(LOCAL_INTERNAL_SOURCE_ID, "unused");
        floor.kind = SourceKind::LocalInternal;
        floor.mount_path = PathBuf::from("/var/lib/evo/music");
        ctx.registry.register(floor).await.unwrap();
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RemoveSourcePayload {
                v: LIBRARY_PAYLOAD_VERSION,
                source_id: "usb-audio".to_string(),
                scrub_mpd_entries: true,
                consumer_stop: true,
            },
        )
        .await
        .unwrap();

        assert!(
            d.seen().is_empty(),
            "a rename scrub must not reach storage.usb — no detach, no \
             eject; saw {:?}",
            d.seen(),
        );
        assert!(
            ctx.registry.get("usb-audio").await.is_none(),
            "the old name's row is dropped",
        );
        let floor = ctx.registry.get(LOCAL_INTERNAL_SOURCE_ID).await.unwrap();
        assert_eq!(
            floor.track_count, 2,
            "the floor must lose the three songs that lived under \
             the previous USB name",
        );
    }

    #[tokio::test]
    async fn a_rename_scrub_leaves_the_operator_queue_alone() {
        // The old name's queue URIs go stale after remount.
        // Rewriting them is `library.rewrite_uri_prefix` after
        // the new tree is back. Emptying the queue here would
        // be a Remove the operator did not ask for.
        let (mut conn, log) = live_queue_conn(
            vec![
                (11, "USB/MUSIC/a.flac".to_string()),
                (12, "USB/MUSIC/b.flac".to_string()),
            ],
            Some(0),
        )
        .await;
        let ctx = ctx_logging_to(&log);
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RemoveSourcePayload {
                v: LIBRARY_PAYLOAD_VERSION,
                source_id: "usb-audio".to_string(),
                scrub_mpd_entries: true,
                consumer_stop: true,
            },
        )
        .await
        .unwrap();

        assert_eq!(
            remaining_queue(&mut conn).await,
            vec![
                "USB/MUSIC/a.flac".to_string(),
                "USB/MUSIC/b.flac".to_string(),
            ],
            "a rename scrub is not a Remove; the queue is untouched",
        );
        let seen = log.lock().unwrap().clone();
        assert!(
            seen.iter().all(|c| !c.starts_with("stop")),
            "nor is the player stopped: {seen:?}",
        );
        assert!(
            seen.iter()
                .all(|c| !c.starts_with("DISPATCH storage.usb.safe_remove")),
            "rename must not eject: {seen:?}",
        );
    }

    #[tokio::test]
    async fn a_remove_drops_usb_rows_from_stored_playlists() {
        // Queue release already runs on Remove. Stored lists
        // still held USB/MUSIC after the floor was scrubbed —
        // gone-curation retains an unresolved leftover so a
        // rename does not empty them. Remove must drop those
        // rows. INTERNAL and a neighbour stick stay.
        let (mut conn, log) = live_queue_conn(Vec::new(), None).await;
        let ctx = ctx_logging_to(&log);
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();
        conn.playlistadd("__favourites__", "USB/MUSIC/loved.flac")
            .await
            .unwrap();
        conn.playlistadd("__favourites__", "INTERNAL/keep.flac")
            .await
            .unwrap();
        conn.playlistadd("Road", "USB/MUSIC/a.flac").await.unwrap();
        conn.playlistadd("Road", "USB/MUSIC2/other.flac")
            .await
            .unwrap();
        conn.playlistadd("Road", "INTERNAL/keep.flac")
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("usb-audio", false),
        )
        .await
        .unwrap();

        let fav: Vec<String> = conn
            .listplaylistinfo("__favourites__")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.file_path)
            .collect();
        assert_eq!(fav, vec!["INTERNAL/keep.flac".to_string()]);
        let road: Vec<String> = conn
            .listplaylistinfo("Road")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.file_path)
            .collect();
        assert_eq!(
            road,
            vec![
                "USB/MUSIC2/other.flac".to_string(),
                "INTERNAL/keep.flac".to_string(),
            ],
        );
        let seen = log.lock().unwrap().clone();
        assert!(
            seen.iter().all(|c| !c.starts_with("playlistclear")
                && !c.starts_with("save")
                && !c.starts_with("clear")),
            "Remove drops matching rows; it does not wipe the list: {seen:?}",
        );
    }

    #[tokio::test]
    async fn a_rename_scrub_leaves_stored_playlist_uris() {
        // Rename remounts. The old name's stored URIs are
        // rewritten after the new tree is back. Dropping them
        // here would empty favourites the operator did not
        // ask to clear.
        let (mut conn, log) = live_queue_conn(Vec::new(), None).await;
        let ctx = ctx_logging_to(&log);
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();
        conn.playlistadd("__favourites__", "USB/MUSIC/loved.flac")
            .await
            .unwrap();
        conn.playlistadd("Road", "USB/MUSIC/a.flac").await.unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RemoveSourcePayload {
                v: LIBRARY_PAYLOAD_VERSION,
                source_id: "usb-audio".to_string(),
                scrub_mpd_entries: true,
                consumer_stop: true,
            },
        )
        .await
        .unwrap();

        let fav: Vec<String> = conn
            .listplaylistinfo("__favourites__")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.file_path)
            .collect();
        assert_eq!(fav, vec!["USB/MUSIC/loved.flac".to_string()]);
        let road: Vec<String> = conn
            .listplaylistinfo("Road")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.file_path)
            .collect();
        assert_eq!(road, vec!["USB/MUSIC/a.flac".to_string()]);
    }

    #[tokio::test]
    async fn a_rename_park_releases_usb_rows_and_leaves_the_rest() {
        // Playing or stopped, queued USB tracks hold the tree
        // open. Park takes those rows off MPD so umount can
        // run. INTERNAL and a neighbour stick stay.
        let (mut conn, log) = live_queue_conn(
            vec![
                (10, "INTERNAL/keep.flac".to_string()),
                (11, "USB/Audio/a.flac".to_string()),
                (12, "USB/Audio2/other.flac".to_string()),
                (13, "USB/Audio/b.flac".to_string()),
            ],
            None,
        )
        .await;
        let ctx = ctx_logging_to(&log);

        let parked = handle_park_uri_prefix(
            &queue_ctx_for(&ctx),
            &mut conn,
            ParkUriPrefixPayload {
                v: LIBRARY_PAYLOAD_VERSION,
                prefix: "USB/Audio".to_string(),
            },
        )
        .await
        .unwrap();

        assert_eq!(parked.items.len(), 2);
        assert_eq!(
            remaining_queue(&mut conn).await,
            vec![
                "INTERNAL/keep.flac".to_string(),
                "USB/Audio2/other.flac".to_string(),
            ],
        );
        let seen = log.lock().unwrap().clone();
        assert!(
            seen.iter().all(|c| !c.starts_with("clear")),
            "park is not a Remove of the whole queue: {seen:?}",
        );
    }

    #[tokio::test]
    async fn a_rename_restore_puts_parked_rows_back_under_the_new_name() {
        let (mut conn, log) =
            live_queue_conn(vec![(10, "INTERNAL/keep.flac".to_string())], None)
                .await;
        let ctx = ctx_logging_to(&log);

        let out = handle_restore_parked_uris(
            &queue_ctx_for(&ctx),
            &mut conn,
            RestoreParkedUrisPayload {
                v: LIBRARY_PAYLOAD_VERSION,
                items: vec![
                    crate::queue::ParkedQueueItem {
                        position: 1,
                        uri: "USB/Road-Trip/a.flac".to_string(),
                    },
                    crate::queue::ParkedQueueItem {
                        position: 2,
                        uri: "USB/Road-Trip/b.flac".to_string(),
                    },
                ],
                playing: false,
                paused: false,
                current: None,
                update_prefix: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(out.restored, 2);
        assert_eq!(
            remaining_queue(&mut conn).await,
            vec![
                "INTERNAL/keep.flac".to_string(),
                "USB/Road-Trip/a.flac".to_string(),
                "USB/Road-Trip/b.flac".to_string(),
            ],
        );
        let seen = log.lock().unwrap().clone();
        assert!(
            seen.iter()
                .all(|c| !c.starts_with("clear") && !c.starts_with("stop")),
            "restore is not a Remove: {seen:?}",
        );
    }

    #[tokio::test]
    async fn a_rename_rewrite_moves_favourite_uris_onto_the_new_name() {
        // Favourites and a stored playlist hold USB leftover
        // URIs. They do not block umount; they go stale after
        // remount unless this pass rewrites them. INTERNAL stays.
        let (mut conn, log) = live_queue_conn(Vec::new(), None).await;
        let ctx = ctx_logging_to(&log);
        conn.playlistadd("__favourites__", "USB/Audio/loved.flac")
            .await
            .unwrap();
        conn.playlistadd("Road", "USB/Audio/b.flac").await.unwrap();
        conn.playlistadd("Road", "INTERNAL/keep.flac")
            .await
            .unwrap();

        handle_rewrite_uri_prefix(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RewriteUriPrefixPayload {
                v: LIBRARY_PAYLOAD_VERSION,
                from_prefix: "USB/Audio".to_string(),
                to_prefix: "USB/Road-Trip".to_string(),
            },
        )
        .await
        .unwrap();

        let fav: Vec<String> = conn
            .listplaylistinfo("__favourites__")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.file_path)
            .collect();
        assert_eq!(fav, vec!["USB/Road-Trip/loved.flac".to_string()]);
        let road: Vec<String> = conn
            .listplaylistinfo("Road")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.file_path)
            .collect();
        assert_eq!(
            road,
            vec![
                "USB/Road-Trip/b.flac".to_string(),
                "INTERNAL/keep.flac".to_string(),
            ],
        );
    }

    #[tokio::test]
    async fn a_rename_rewrite_moves_queue_uris_onto_the_new_name() {
        // After remount the files live under USB/Audio. The
        // queue still holds USB/MUSIC. Rewrite in place: keep
        // INTERNAL, leave the neighbour stick, never clear.
        let (mut conn, log) = live_queue_conn(
            vec![
                (10, "INTERNAL/keep.flac".to_string()),
                (11, "USB/MUSIC/a.flac".to_string()),
                (12, "USB/MUSIC2/other.flac".to_string()),
                (13, "USB/MUSIC/b.flac".to_string()),
            ],
            None,
        )
        .await;
        let ctx = ctx_logging_to(&log);

        let out = handle_rewrite_uri_prefix(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RewriteUriPrefixPayload {
                v: LIBRARY_PAYLOAD_VERSION,
                from_prefix: "USB/MUSIC".to_string(),
                to_prefix: "USB/Audio".to_string(),
            },
        )
        .await
        .unwrap();

        assert_eq!(out.rewritten, 2);
        assert_eq!(
            remaining_queue(&mut conn).await,
            vec![
                "INTERNAL/keep.flac".to_string(),
                "USB/Audio/a.flac".to_string(),
                "USB/MUSIC2/other.flac".to_string(),
                "USB/Audio/b.flac".to_string(),
            ],
        );
        let seen = log.lock().unwrap().clone();
        assert!(
            seen.iter()
                .all(|c| !c.starts_with("clear") && !c.starts_with("stop")),
            "a rewrite is not a Remove: {seen:?}",
        );
        assert!(
            seen.iter().any(|c| c.starts_with("addid")),
            "the new path is inserted before the old row is dropped: {seen:?}",
        );
    }

    #[tokio::test]
    async fn a_rewrite_refuses_a_whole_tree_prefix() {
        let (mut conn, log) =
            live_queue_conn(vec![(11, "USB/MUSIC/a.flac".to_string())], None)
                .await;
        let ctx = ctx_logging_to(&log);
        let err = handle_rewrite_uri_prefix(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RewriteUriPrefixPayload {
                v: LIBRARY_PAYLOAD_VERSION,
                from_prefix: "USB".to_string(),
                to_prefix: "USB/Audio".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, VerbError::RewritePrefixInvalid),
            "USB alone would take every stick: {err}"
        );
        assert_eq!(
            remaining_queue(&mut conn).await,
            vec!["USB/MUSIC/a.flac".to_string()],
            "a refused rewrite leaves the queue",
        );
    }

    #[tokio::test]
    async fn a_consumer_stop_drops_the_row_without_detaching_the_volume() {
        // rename and repair stop consumers before they touch the
        // volume: rename remounts it under a new id, repair runs
        // fsck against it. Handing either to safe_remove would
        // detach and eject the thing they are about to work on.
        let d = Arc::new(RecordingDispatcher::default());
        let ctx = ctx_with_dispatcher(Arc::clone(&d));
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();
        let mut conn = mock_conn().await;

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RemoveSourcePayload {
                v: LIBRARY_PAYLOAD_VERSION,
                source_id: "usb-audio".to_string(),
                scrub_mpd_entries: false,
                consumer_stop: true,
            },
        )
        .await
        .unwrap();

        assert!(
            d.seen().is_empty(),
            "a consumer-stop must not reach storage.usb — no detach, no \
             eject; saw {:?}",
            d.seen(),
        );
        assert!(
            ctx.registry.get("usb-audio").await.is_none(),
            "the row is dropped so MPD lets go of the tree",
        );
    }

    // ----- the household door -----

    /// Answers `household.require` open or locked, and records every
    /// dispatch it is given.
    struct Door {
        locked: bool,
        seen: std::sync::Mutex<Vec<(String, String)>>,
    }

    impl Door {
        fn new(locked: bool) -> Arc<Self> {
            Arc::new(Self {
                locked,
                seen: std::sync::Mutex::new(Vec::new()),
            })
        }
        fn asked(&self) -> usize {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, v)| v == "household.require")
                .count()
        }
        fn other(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, v)| v != "household.require")
                .map(|(_, v)| v.clone())
                .collect()
        }
    }

    impl ShelfRequestDispatcher for Door {
        fn dispatch<'a>(
            &'a self,
            shelf: &'a str,
            request_type: &'a str,
            payload: Vec<u8>,
            _instance_id: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<u8>,
                            evo_plugin_sdk::contract::ShelfDispatchError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            self.seen
                .lock()
                .unwrap()
                .push((shelf.to_string(), request_type.to_string()));
            let reply = if request_type == "household.require" {
                let asked: serde_json::Value =
                    serde_json::from_slice(&payload).unwrap();
                assert_eq!(asked["scope"], "network_admin");
                assert_eq!(shelf, "evo.household");
                if self.locked {
                    Err(evo_plugin_sdk::contract::ShelfDispatchError::Refused {
                        subclass: "household_policy_locked".to_string(),
                        detail: "the household policy protects this group"
                            .to_string(),
                    })
                } else {
                    Ok(br#"{"household_door":"open"}"#.to_vec())
                }
            } else {
                Ok(Vec::new())
            };
            Box::pin(async move { reply })
        }
    }

    fn door_ctx(d: &Arc<Door>) -> LibraryContext {
        LibraryContext::new(
            PathBuf::from("/var/lib/evo/music"),
            SourceRegistry::new(),
            Arc::new(NullAnn),
            Some(Arc::clone(d) as Arc<dyn ShelfRequestDispatcher>),
        )
    }

    fn nas_record(id: &str) -> SourceRecord {
        let mut nas = usb_record(id, "unused");
        nas.kind = SourceKind::NetworkNasSmb {
            server: "192.0.2.10".to_string(),
            share: "Music".to_string(),
            username: "operator".to_string(),
        };
        nas.mount_path = PathBuf::from("/var/lib/evo/music/NAS/Music");
        nas
    }

    fn add_nas_payload() -> AddSourcePayload {
        AddSourcePayload {
            v: LIBRARY_PAYLOAD_VERSION,
            display_name: "Music".to_string(),
            kind: SourceKind::NetworkNasSmb {
                server: "192.0.2.10".to_string(),
                share: "Music".to_string(),
                username: "operator".to_string(),
            },
            mount_path: PathBuf::from("/var/lib/evo/music/NAS/Music"),
            scan_policy: None,
            probe_cadence_ms: None,
            cloud_eager_scan_acknowledged: None,
        }
    }

    fn assert_locked(err: &VerbError) {
        match err {
            VerbError::Refused { subclass, .. } => {
                assert_eq!(subclass, "household_policy_locked")
            }
            other => panic!("expected the household refusal, got {other:?}"),
        }
    }

    /// At a locked household a share cannot be
    /// removed by a caller without a sitting, and the refusal
    /// changes nothing: the row stays, the queue stays, MPD is not
    /// told to update, USB is not reached. RED if the gate goes.
    #[tokio::test]
    async fn a_locked_door_refuses_a_share_remove_and_changes_nothing() {
        let (mut conn, log) = live_queue_conn(
            vec![
                (11, "NAS/Music/a.flac".to_string()),
                (12, "INTERNAL/keep.flac".to_string()),
            ],
            Some(0),
        )
        .await;
        let d = Door::new(true);
        let ctx = door_ctx(&d);
        ctx.registry
            .register(nas_record("nas-music"))
            .await
            .unwrap();

        let err = remove_source_for_consumer(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("nas-music", false),
        )
        .await
        .unwrap_err();

        assert_locked(&err);
        assert!(ctx.registry.get("nas-music").await.is_some(), "row kept");
        assert_eq!(
            remaining_queue(&mut conn).await,
            vec![
                "NAS/Music/a.flac".to_string(),
                "INTERNAL/keep.flac".to_string()
            ],
            "queue untouched"
        );
        let seen = log.lock().unwrap().clone();
        for forbidden in ["update", "rescan", "deleteid", "clear"] {
            assert!(
                seen.iter().all(|c| !c.starts_with(forbidden)),
                "{forbidden} sent on a refused remove: {seen:?}"
            );
        }
        assert_eq!(d.asked(), 1);
        assert!(
            d.other().is_empty(),
            "no other verb reached: {:?}",
            d.other()
        );
    }

    /// `consumer_stop` still drops the registry row, so it is not an
    /// exemption: a caller cannot name its way round the door.
    #[tokio::test]
    async fn consumer_stop_is_not_a_way_round_the_door() {
        let d = Door::new(true);
        let ctx = door_ctx(&d);
        ctx.registry
            .register(nas_record("nas-music"))
            .await
            .unwrap();
        let mut conn = mock_conn().await;

        let err = remove_source_for_consumer(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("nas-music", true),
        )
        .await
        .unwrap_err();

        assert_locked(&err);
        assert!(ctx.registry.get("nas-music").await.is_some());
    }

    /// An open door changes nothing about what Remove does.
    #[tokio::test]
    async fn an_open_door_lets_a_share_remove_proceed() {
        let d = Door::new(false);
        let ctx = door_ctx(&d);
        ctx.registry
            .register(nas_record("nas-music"))
            .await
            .unwrap();
        let mut conn = mock_conn().await;

        remove_source_for_consumer(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("nas-music", false),
        )
        .await
        .unwrap();

        assert!(ctx.registry.get("nas-music").await.is_none());
        assert_eq!(d.asked(), 1);
        assert!(d.other().is_empty(), "a share never reaches storage.usb");
    }

    /// Adding a share is protected the same way, and refused adds
    /// register nothing.
    #[tokio::test]
    async fn a_locked_door_refuses_a_share_add_and_registers_nothing() {
        let d = Door::new(true);
        let ctx = door_ctx(&d);

        let err = add_source_for_consumer(&ctx, add_nas_payload())
            .await
            .unwrap_err();

        assert_locked(&err);
        assert!(
            ctx.registry.snapshot().await.is_empty(),
            "nothing registered"
        );
        assert_eq!(d.asked(), 1);
    }

    #[tokio::test]
    async fn an_open_door_lets_a_share_add_proceed() {
        let d = Door::new(false);
        let ctx = door_ctx(&d);

        let res = add_source_for_consumer(&ctx, add_nas_payload()).await;

        assert!(res.is_ok(), "{res:?}");
        assert_eq!(ctx.registry.snapshot().await.len(), 1);
        assert_eq!(d.asked(), 1);
    }

    /// USB is untouched: its Remove and Add never ask the door here.
    /// Remove's own gate is the nested `storage.usb.safe_remove`.
    #[tokio::test]
    async fn usb_is_not_gated_by_this_door() {
        let d = Door::new(true);
        let ctx = door_ctx(&d);
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();
        let mut conn = mock_conn().await;

        // rename/repair path: consumer_stop drops the row without
        // the handover, so the dispatcher sees nothing at all.
        remove_source_for_consumer(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("usb-audio", true),
        )
        .await
        .unwrap();
        assert!(ctx.registry.get("usb-audio").await.is_none());

        let usb_add = AddSourcePayload {
            v: LIBRARY_PAYLOAD_VERSION,
            display_name: "Stick".to_string(),
            kind: usb_record("x", "y").kind,
            mount_path: PathBuf::from("/var/lib/evo/music/USB/stick"),
            scan_policy: None,
            probe_cadence_ms: None,
            cloud_eager_scan_acknowledged: None,
        };
        add_source_checked(&ctx, usb_add, &StickHost).await.unwrap();

        assert_eq!(d.asked(), 0, "USB never asks the household door here");
    }

    /// A host with one stick mounted where `storage.usb` puts it.
    struct StickHost;

    impl crate::usb_claim::HostMounts for StickHost {
        fn mountinfo(&self) -> std::io::Result<String> {
            Ok("36 25 8:1 / /var/lib/evo/music/USB/stick rw - vfat /dev/sda1 rw\n\
                40 25 0:40 / /var/lib/evo/music/USB/share rw - cifs //nas/x rw\n"
                .to_string())
        }
        fn canonical(&self, path: &str) -> Option<PathBuf> {
            match path {
                "/dev/disk/by-uuid/test" | "/dev/sda1" => {
                    Some(PathBuf::from("/dev/sda1"))
                }
                _ => None,
            }
        }
    }

    fn usb_add_at(path: &str) -> AddSourcePayload {
        AddSourcePayload {
            v: LIBRARY_PAYLOAD_VERSION,
            display_name: "Stick".to_string(),
            kind: usb_record("x", "y").kind,
            mount_path: PathBuf::from(path),
            scan_policy: None,
            probe_cadence_ms: None,
            cloud_eager_scan_acknowledged: None,
        }
    }

    /// The operator-visible contract: a consumer cannot
    /// register an arbitrary path as a USB source, at any household
    /// level. Nothing is registered, and nothing is probed.
    #[tokio::test]
    async fn an_arbitrary_path_is_never_registered_as_usb() {
        for open_door in [false, true] {
            let d = Door::new(!open_door);
            let ctx = door_ctx(&d);
            for path in [
                "/etc",
                "/var/lib/evo/music/INTERNAL",
                "/var/lib/evo/music/NAS/Music",
                "/var/lib/evo/music/USB/ghost",
                "/var/lib/evo/music/USB/share",
                "/var/lib/evo/music/USB/../NAS/Music",
            ] {
                let err =
                    add_source_checked(&ctx, usb_add_at(path), &StickHost)
                        .await
                        .unwrap_err();
                assert!(
                    matches!(err, VerbError::UsbClaimInvalid { .. }),
                    "{path}: {err:?}"
                );
            }
            assert!(
                ctx.registry.snapshot().await.is_empty(),
                "nothing registered (door open: {open_door})"
            );
        }
    }

    /// Hotplug must not invert: a stick that is really mounted is
    /// registered at a locked household, with no door question.
    #[tokio::test]
    async fn a_genuine_stick_registers_even_at_a_locked_door() {
        let d = Door::new(true);
        let ctx = door_ctx(&d);
        let res = add_source_checked(
            &ctx,
            usb_add_at("/var/lib/evo/music/USB/stick"),
            &StickHost,
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(ctx.registry.snapshot().await.len(), 1);
        assert_eq!(d.asked(), 0);
    }

    /// The verb entry a consumer reaches checks against the real
    /// host. In a test there is no such mount, so the claim fails.
    /// RED if the entry stops checking.
    #[tokio::test]
    async fn the_consumer_entry_checks_the_claim_against_the_host() {
        let d = Door::new(false);
        let ctx = door_ctx(&d);
        let err = add_source_for_consumer(
            &ctx,
            usb_add_at("/var/lib/evo/music/USB/stick"),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, VerbError::UsbClaimInvalid { .. }), "{err:?}");
        assert!(ctx.registry.snapshot().await.is_empty());
    }

    /// The background handler is not the consumer entry. A share
    /// retired by the shares sync is removed at a locked household,
    /// because no consumer asked for it.
    #[tokio::test]
    async fn the_background_handler_is_not_gated() {
        let d = Door::new(true);
        let ctx = door_ctx(&d);
        ctx.registry
            .register(nas_record("nas-music"))
            .await
            .unwrap();
        let mut conn = mock_conn().await;

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("nas-music", false),
        )
        .await
        .unwrap();

        assert!(ctx.registry.get("nas-music").await.is_none());
        assert_eq!(d.asked(), 0);
    }

    /// No dispatcher at admission: the door cannot be asked, so a
    /// protected change is refused, as a USB remove without a
    /// dispatcher already is.
    #[tokio::test]
    async fn a_door_that_cannot_be_asked_is_not_an_open_one() {
        let ctx = LibraryContext::new(
            PathBuf::from("/var/lib/evo/music"),
            SourceRegistry::new(),
            Arc::new(NullAnn),
            None,
        );
        ctx.registry
            .register(nas_record("nas-music"))
            .await
            .unwrap();
        let mut conn = mock_conn().await;

        let err = remove_source_for_consumer(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("nas-music", false),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, VerbError::Mpd { .. }), "{err:?}");
        assert!(ctx.registry.get("nas-music").await.is_some());
    }

    /// The consumer's verb entry is the gated one, and the shares
    /// sync is not. A call site that swapped back would reopen
    /// the hole with every other pin green.
    #[test]
    fn the_verb_entry_is_gated_and_the_sync_is_not() {
        let shelves = include_str!("shelves.rs");
        assert!(shelves.contains("library::add_source_for_consumer("));
        assert!(shelves.contains("library::remove_source_for_consumer("));
        assert!(!shelves.contains("library::handle_add_source("));
        assert!(!shelves.contains("library::handle_remove_source("));
        let sync = include_str!("network_shares_sync.rs");
        assert!(sync.contains("handle_remove_source("));
        assert!(!sync.contains("_for_consumer"));
    }

    #[tokio::test]
    async fn removing_a_non_usb_source_does_not_call_safe_remove() {
        let d = Arc::new(RecordingDispatcher::default());
        let ctx = ctx_with_dispatcher(Arc::clone(&d));
        let mut nas = usb_record("nas-music", "unused");
        nas.kind = SourceKind::NetworkNasSmb {
            server: "192.0.2.10".to_string(),
            share: "Music".to_string(),
            username: "operator".to_string(),
        };
        nas.mount_path = PathBuf::from("/var/lib/evo/music/NAS/music");
        ctx.registry.register(nas).await.unwrap();
        let mut conn = mock_conn().await;

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            RemoveSourcePayload {
                v: LIBRARY_PAYLOAD_VERSION,
                source_id: "nas-music".to_string(),
                scrub_mpd_entries: false,
                consumer_stop: false,
            },
        )
        .await
        .unwrap();

        assert!(d.seen().is_empty(), "only a USB source hands over");
        assert!(ctx.registry.get("nas-music").await.is_none());
    }

    #[tokio::test]
    async fn removing_a_nas_source_releases_the_queue_like_usb() {
        // SMB Remove is USB Remove. Queue,
        // playlists, favourites. A Connected share that leaves
        // must take its tracks out of the queue, not leave a
        // 400 browse of a URI that is gone.
        let (mut conn, log) = live_queue_conn(
            vec![
                (11, "NAS/Music/a.flac".to_string()),
                (12, "INTERNAL/keep.flac".to_string()),
                (13, "NAS/Music/b.flac".to_string()),
            ],
            Some(0),
        )
        .await;
        let ctx = ctx_logging_to(&log);
        let mut nas = usb_record("nas-music", "unused");
        nas.kind = SourceKind::NetworkNasSmb {
            server: "192.0.2.10".to_string(),
            share: "Music".to_string(),
            username: "operator".to_string(),
        };
        nas.mount_path = PathBuf::from("/var/lib/evo/music/NAS/Music");
        ctx.registry.register(nas).await.unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("nas-music", false),
        )
        .await
        .unwrap();

        assert_eq!(
            remaining_queue(&mut conn).await,
            vec!["INTERNAL/keep.flac".to_string()],
            "NAS tracks leave the queue; INTERNAL stays",
        );
        assert!(
            ctx.registry.get("nas-music").await.is_none(),
            "the library row is gone",
        );
        let seen = log.lock().unwrap().clone();
        assert!(
            seen.iter().any(|c| c.starts_with("deleteid")),
            "the queue door ran: {seen:?}",
        );
        assert!(
            seen.iter().all(|c| !c.starts_with("DISPATCH")),
            "NAS does not hand a volume to USB: {seen:?}",
        );
    }

    /// A dispatcher that writes into the same log the mock MPD
    /// records commands in, so one ordered sequence shows both
    /// what was asked of MPD and when the volume was handed
    /// over.
    struct OrderedDispatcher {
        log: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl ShelfRequestDispatcher for OrderedDispatcher {
        fn dispatch<'a>(
            &'a self,
            _shelf: &'a str,
            request_type: &'a str,
            payload: Vec<u8>,
            _instance_id: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<u8>,
                            evo_plugin_sdk::contract::ShelfDispatchError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let body = String::from_utf8_lossy(&payload).into_owned();
            self.log
                .lock()
                .unwrap()
                .push(format!("DISPATCH {request_type} {body}"));
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn ctx_logging_to(
        log: &Arc<std::sync::Mutex<Vec<String>>>,
    ) -> LibraryContext {
        let d = Arc::new(OrderedDispatcher {
            log: Arc::clone(log),
        });
        LibraryContext::new(
            PathBuf::from("/var/lib/evo/music"),
            SourceRegistry::new(),
            Arc::new(NullAnn),
            Some(d as Arc<dyn ShelfRequestDispatcher>),
        )
    }

    fn remove_payload(
        source_id: &str,
        consumer_stop: bool,
    ) -> RemoveSourcePayload {
        RemoveSourcePayload {
            v: LIBRARY_PAYLOAD_VERSION,
            source_id: source_id.to_string(),
            scrub_mpd_entries: false,
            consumer_stop,
        }
    }

    #[tokio::test]
    async fn remove_drops_the_sticks_queue_items_before_the_handover() {
        // Three tracks off the stick queued, the second of them
        // playing. Remove takes all three out and stops the
        // player before storage.usb is asked for the volume: a
        // queued track is an open file, and an open file is the
        // EBUSY that turns a clean umount into a lazy detach.
        let (mut conn, log) = live_queue_conn(
            vec![
                (11, "USB/MUSIC/a.flac".to_string()),
                (12, "USB/MUSIC/b.flac".to_string()),
                (13, "USB/MUSIC/c.flac".to_string()),
            ],
            Some(1),
        )
        .await;
        let ctx = ctx_logging_to(&log);
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("usb-audio", false),
        )
        .await
        .unwrap();

        assert!(
            remaining_queue(&mut conn).await.is_empty(),
            "every queue item under the stick must be gone",
        );

        let seen = log.lock().unwrap().clone();
        let deletes = seen.iter().filter(|c| c.starts_with("deleteid")).count();
        assert_eq!(deletes, 3, "one deleteid per queued track: {seen:?}");
        let handover = seen
            .iter()
            .position(|c| c.starts_with("DISPATCH storage.usb.safe_remove"))
            .expect("the volume must still be handed over");
        let last_delete = seen
            .iter()
            .rposition(|c| c.starts_with("deleteid"))
            .expect("deleteid");
        assert!(
            last_delete < handover,
            "the queue is released before the detach, not after: {seen:?}",
        );
        let stop = seen
            .iter()
            .position(|c| c.starts_with("stop"))
            .expect("the playing track was about to be deleted");
        assert!(
            stop < last_delete,
            "stop the player before pulling its song out: {seen:?}",
        );
        assert!(
            seen.iter().all(|c| !c.starts_with("clear")),
            "clear would take INTERNAL with it: {seen:?}",
        );
    }

    #[tokio::test]
    async fn a_usb_remove_leaves_the_internal_tracks_in_the_queue() {
        // Mixed queue, INTERNAL playing. The stick's two tracks
        // go; both INTERNAL tracks stay, in order, and the
        // player is not stopped — it is not playing the thing
        // that is leaving.
        let (mut conn, log) = live_queue_conn(
            vec![
                (11, "INTERNAL/one.flac".to_string()),
                (12, "USB/MUSIC/a.flac".to_string()),
                (13, "INTERNAL/two.flac".to_string()),
                (14, "USB/MUSIC/b.flac".to_string()),
            ],
            Some(0),
        )
        .await;
        let ctx = ctx_logging_to(&log);
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("usb-audio", false),
        )
        .await
        .unwrap();

        assert_eq!(
            remaining_queue(&mut conn).await,
            vec![
                "INTERNAL/one.flac".to_string(),
                "INTERNAL/two.flac".to_string(),
            ],
            "INTERNAL is not this source and does not leave with it",
        );
        let seen = log.lock().unwrap().clone();
        assert!(
            seen.iter().all(|c| !c.starts_with("stop")),
            "the current song was INTERNAL; nothing to stop for: {seen:?}",
        );
    }

    #[tokio::test]
    async fn removing_one_stick_does_not_take_the_neighbours_tracks() {
        // `USB/MUSIC` is not a string prefix of the queue — it
        // is a path prefix. `USB/MUSIC2` is a different volume.
        let (mut conn, log) = live_queue_conn(
            vec![
                (11, "USB/MUSIC/a.flac".to_string()),
                (12, "USB/MUSIC2/b.flac".to_string()),
            ],
            None,
        )
        .await;
        let ctx = ctx_logging_to(&log);
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();
        ctx.registry
            .register(usb_record("usb-audio-2", "MUSIC2"))
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("usb-audio", false),
        )
        .await
        .unwrap();

        assert_eq!(
            remaining_queue(&mut conn).await,
            vec!["USB/MUSIC2/b.flac".to_string()],
            "the neighbouring stick's track stays queued",
        );
    }

    #[tokio::test]
    async fn a_remove_on_an_empty_queue_still_hands_the_volume_over() {
        let (mut conn, log) = live_queue_conn(vec![], None).await;
        let ctx = ctx_logging_to(&log);
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("usb-audio", false),
        )
        .await
        .unwrap();

        let seen = log.lock().unwrap().clone();
        assert!(
            seen.iter().all(|c| !c.starts_with("deleteid")),
            "nothing was queued, so nothing is deleted: {seen:?}",
        );
        assert!(
            seen.iter()
                .any(|c| c.starts_with("DISPATCH storage.usb.safe_remove")),
            "an empty queue does not stop the detach: {seen:?}",
        );
        assert!(ctx.registry.get("usb-audio").await.is_none());
    }

    #[tokio::test]
    async fn a_consumer_stop_leaves_the_operator_queue_alone() {
        // rename and repair put the volume back. Emptying the
        // operator's queue on the way through would be a Remove
        // they did not ask for.
        let (mut conn, log) = live_queue_conn(
            vec![
                (11, "USB/MUSIC/a.flac".to_string()),
                (12, "USB/MUSIC/b.flac".to_string()),
            ],
            Some(0),
        )
        .await;
        let ctx = ctx_logging_to(&log);
        ctx.registry
            .register(usb_record("usb-audio", "MUSIC"))
            .await
            .unwrap();

        handle_remove_source(
            &ctx,
            &queue_ctx_for(&ctx),
            &mut conn,
            remove_payload("usb-audio", true),
        )
        .await
        .unwrap();

        assert_eq!(
            remaining_queue(&mut conn).await,
            vec![
                "USB/MUSIC/a.flac".to_string(),
                "USB/MUSIC/b.flac".to_string(),
            ],
            "a consumer-stop is not a Remove; the queue is untouched",
        );
        let seen = log.lock().unwrap().clone();
        assert!(
            seen.iter().all(|c| !c.starts_with("stop")),
            "nor is the player stopped: {seen:?}",
        );
    }

    #[test]
    fn sanitise_id_lowercases_alphanumerics() {
        assert_eq!(sanitise_id("My NAS 2025"), "my-nas-2025");
    }

    #[test]
    fn sanitise_id_collapses_separators() {
        assert_eq!(sanitise_id("My   NAS"), "my-nas");
        assert_eq!(sanitise_id("My---NAS"), "my-nas");
    }

    #[test]
    fn sanitise_id_strips_punctuation() {
        assert_eq!(sanitise_id("MyNAS!@#"), "mynas");
    }

    #[test]
    fn sanitise_id_falls_back_to_source_when_empty() {
        assert_eq!(sanitise_id("!!!"), "source");
        assert_eq!(sanitise_id(""), "source");
    }

    #[test]
    fn check_version_accepts_matching() {
        assert!(check_version(1, "x").is_ok());
    }

    #[test]
    fn check_version_refuses_mismatched() {
        let err = check_version(99, "x").unwrap_err();
        assert!(matches!(err, VerbError::PayloadVersion { .. }));
    }

    #[test]
    fn is_cloud_matches_gdrive_and_onedrive() {
        assert!(is_cloud(&SourceKind::CloudGdrive {
            account_ref: "x".into()
        }));
        assert!(is_cloud(&SourceKind::CloudOnedrive {
            account_ref: "x".into()
        }));
        assert!(!is_cloud(&SourceKind::LocalInternal));
        assert!(!is_cloud(&SourceKind::NetworkDlna {
            control_url: String::new(),
            base_url: String::new(),
            service_id: "x".into()
        }));
    }

    #[tokio::test]
    async fn list_sources_returns_empty_envelope_before_announce() {
        let ctx = ctx();
        let env = handle_list_sources(&ctx).await;
        assert_eq!(env["v"], 1);
        assert_eq!(env["total"], 0);
    }

    // --- render_source_row: per-kind wire shape ------------------

    fn local_source_fixture() -> SourceRecord {
        SourceRecord {
            id: "local-42".into(),
            display_name: "Local".into(),
            kind: SourceKind::LocalInternal,
            mount_path: PathBuf::from("/var/lib/evo/music/INTERNAL"),
            mpd_storage_name: Some("internal".into()),
            state: SourceState::Online,
            last_seen_online_at_ms: Some(1_000),
            probe_cadence_ms: 60_000,
            scan_policy: ScanPolicy::EagerIncremental {
                on_online: true,
                on_mount_event: false,
            },
            track_count: 123,
            track_count_available: 100,
            last_scan_at_ms: Some(2_000),
        }
    }

    fn dlna_source_fixture() -> SourceRecord {
        SourceRecord {
            id: "dlna-uuid-abc".into(),
            display_name: "MediaServer".into(),
            kind: SourceKind::NetworkDlna {
                service_id: "uuid:abc".into(),
                control_url: "http://192.0.2.10:8096/dlna/cd/control".into(),
                base_url: "http://192.0.2.10:8096".into(),
            },
            mount_path: PathBuf::from("/var/lib/evo/dlna/uuid:abc"),
            mpd_storage_name: None,
            state: SourceState::Online,
            last_seen_online_at_ms: Some(1_000),
            probe_cadence_ms: 60_000,
            scan_policy: ScanPolicy::BrowseOnly,
            track_count: 0,
            track_count_available: 0,
            last_scan_at_ms: None,
        }
    }

    #[test]
    fn render_source_row_local_includes_filesystem_fields() {
        let row = render_source_row(&local_source_fixture());
        assert_eq!(row["id"], "local-42");
        assert_eq!(row["display_name"], "Local");
        assert_eq!(row["mount_path"], "/var/lib/evo/music/INTERNAL");
        assert_eq!(row["mpd_storage_name"], "internal");
        assert_eq!(row["track_count"], 123);
        assert_eq!(row["track_count_available"], 100);
        assert_eq!(row["last_scan_at_ms"], 2_000);
    }

    #[test]
    fn render_source_row_dlna_omits_filesystem_fields() {
        let row = render_source_row(&dlna_source_fixture());
        assert_eq!(row["id"], "dlna-uuid-abc");
        assert_eq!(row["display_name"], "MediaServer");
        // A MediaServer is not a filesystem: mount_path,
        // track_count, track_count_available, last_scan_at_ms,
        // and mpd_storage_name are not emitted on the wire.
        assert!(
            !row.as_object().unwrap().contains_key("mount_path"),
            "row = {row}"
        );
        assert!(!row.as_object().unwrap().contains_key("track_count"));
        assert!(!row
            .as_object()
            .unwrap()
            .contains_key("track_count_available"));
        assert!(!row.as_object().unwrap().contains_key("last_scan_at_ms"));
        assert!(!row.as_object().unwrap().contains_key("mpd_storage_name"));
        // The MediaServer identity remains present.
        assert_eq!(row["kind"]["kind"], "network_dlna");
        assert_eq!(row["kind"]["service_id"], "uuid:abc");
    }

    // --- render_dlna_browse_entry: single-field dlna: identity --

    #[test]
    fn render_dlna_browse_entry_container_uri_is_object_id() {
        // Containers keep the ContentDirectory objectId as
        // `uri` so the UI drills via `library.browse_library`
        // with `path = uri` (same contract as local folders).
        // No `stable_uri` field on containers — containers are
        // not stored in favourites / playlists; the identity
        // is only meaningful for leaf items.
        let src = json!({
            "kind":        "directory",
            "name":        "Rock",
            "path":        "12$34",
            "child_count": 200,
        });
        let out = render_dlna_browse_entry(&src, "uuid:server-1");
        assert_eq!(out["kind"], "directory");
        assert_eq!(out["name"], "Rock");
        assert_eq!(out["uri"], "12$34");
        // No leaked auxiliary fields.
        assert!(!out.as_object().unwrap().contains_key("stable_uri"));
        assert!(!out.as_object().unwrap().contains_key("stream_uri"));
    }

    #[test]
    fn render_dlna_browse_entry_item_uri_is_dlna_scheme_verbatim() {
        // source.dlna.browse emits
        // `uri: dlna:<service_id>/<objectId>` on file entries;
        // the mapping passes it through unchanged.
        let src = json!({
            "kind":        "file",
            "name":        "Song.flac",
            "path":        "12$99",
            "title":       "Song",
            "artist":      "Artist",
            "album":       "Album",
            "artwork_url": "http://192.0.2.10:8096/art/xyz",
            "uri":         "dlna:uuid:server-1/12$99",
            "playable":    true,
        });
        let out = render_dlna_browse_entry(&src, "uuid:server-1");
        assert_eq!(out["kind"], "file");
        assert_eq!(out["uri"], "dlna:uuid:server-1/12$99");
        // No `http(s)` stream URL surfaces on the browse wire.
        assert!(!out.as_object().unwrap().values().any(|v| {
            v.as_str().is_some_and(|s| {
                s.starts_with("http://") && s.contains("stream")
            })
        }));
    }

    #[test]
    fn render_dlna_browse_entry_defensive_dlna_compose_on_legacy_stream_url() {
        // If a legacy source.dlna build emits `uri` as an
        // `http(s)` stream URL (pre-follow-up shape), the
        // mapping defensively composes `dlna:<sid>/<oid>` from
        // the entry's `path` + the response's `service_id` so
        // the operator glass NEVER sees `http(s)` from browse.
        let src = json!({
            "kind": "file",
            "name": "Legacy.flac",
            "path": "12$77",
            "uri":  "http://192.0.2.10:8096/stream/legacy.flac",
        });
        let out = render_dlna_browse_entry(&src, "uuid:server-1");
        assert_eq!(out["uri"], "dlna:uuid:server-1/12$77");
    }

    #[test]
    fn render_dlna_browse_entry_item_drops_null_optional_fields() {
        let src = json!({
            "kind": "file",
            "name": "Song.flac",
            "path": "12$99",
            "uri":  "dlna:uuid:server-1/12$99",
            // no title / artist / album / artwork_url present
        });
        let out = render_dlna_browse_entry(&src, "uuid:server-1");
        // Nulls stripped so the wire carries only real values.
        let obj = out.as_object().unwrap();
        assert!(!obj.contains_key("title"));
        assert!(!obj.contains_key("artist"));
        assert!(!obj.contains_key("album"));
        assert!(!obj.contains_key("artwork_url"));
        assert_eq!(out["uri"], "dlna:uuid:server-1/12$99");
    }

    // --- shelf_error_reason: classified strings ------------------

    #[test]
    fn shelf_error_reason_covers_every_variant() {
        assert!(shelf_error_reason(&ShelfDispatchError::NoPluginOnShelf {
            shelf: "audio.dlna".into()
        })
        .contains("no plugin on shelf"));
        assert!(shelf_error_reason(
            &ShelfDispatchError::VerbNotStockedOnShelf {
                shelf: "audio.dlna".into(),
                request_type: "source.dlna.browse".into(),
            }
        )
        .contains("not stocked"));
        assert!(shelf_error_reason(&ShelfDispatchError::Permanent {
            detail: "bad request".into()
        })
        .starts_with("permanent"));
        assert!(shelf_error_reason(&ShelfDispatchError::Transient {
            detail: "server offline".into()
        })
        .starts_with("transient"));
        assert!(shelf_error_reason(&ShelfDispatchError::DeadlineExceeded {
            budget_ms: 15_000
        })
        .contains("15000ms"));
        assert_eq!(
            shelf_error_reason(&ShelfDispatchError::Refused {
                subclass: "household_policy_locked".into(),
                detail: "protected".into(),
            }),
            "refused (household_policy_locked): protected"
        );
        assert!(shelf_error_reason(&ShelfDispatchError::SubstrateFailure {
            detail: "router down".into()
        })
        .starts_with("substrate"));
    }

    // --- browse_dlna_via_source_dlna: peer-dispatch plumbing -----

    /// One captured `dispatch` invocation from the fake below.
    type CapturedCall = (String, String, Vec<u8>);
    type CapturedSlot = Arc<Mutex<Option<CapturedCall>>>;

    struct FakeDispatcher {
        response: Vec<u8>,
        error: Option<ShelfDispatchError>,
        captured: CapturedSlot,
    }

    impl ShelfRequestDispatcher for FakeDispatcher {
        fn dispatch<'a>(
            &'a self,
            shelf: &'a str,
            request_type: &'a str,
            payload: Vec<u8>,
            _instance_id: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<u8>, ShelfDispatchError>,
                    > + Send
                    + 'a,
            >,
        > {
            let captured = Arc::clone(&self.captured);
            let response = self.response.clone();
            let error = self.error.clone();
            Box::pin(async move {
                let mut g = captured.lock().await;
                *g = Some((
                    shelf.to_string(),
                    request_type.to_string(),
                    payload,
                ));
                if let Some(e) = error {
                    return Err(e);
                }
                Ok(response)
            })
        }
    }

    #[tokio::test]
    async fn browse_dlna_dispatches_to_audio_dlna_shelf_and_shapes_envelope() {
        // Canned response from source.dlna.browse — the shape it
        // emits post-follow-up: file entries carry the stable
        // `dlna:<service_id>/<objectId>` identity as `uri`.
        let canned = json!({
            "v":          1,
            "status":     "ok",
            "service_id": "uuid:server-1",
            "path":       "0",
            "entries":    [
                {
                    "kind":        "directory",
                    "name":        "Music",
                    "path":        "12$0",
                    "child_count": 50,
                },
                {
                    "kind":     "file",
                    "name":     "Track.flac",
                    "path":     "12$1",
                    "title":    "Track",
                    "artist":   "Artist",
                    "album":    "Album",
                    "uri":      "dlna:uuid:server-1/12$1",
                    "playable": true,
                },
            ],
            "page":       0,
            "page_size":  50,
            "total":      2,
            "truncated":  false,
            "next_page":  serde_json::Value::Null,
        });
        let captured = Arc::new(Mutex::new(None));
        let disp: Arc<dyn ShelfRequestDispatcher> = Arc::new(FakeDispatcher {
            response: serde_json::to_vec(&canned).unwrap(),
            error: None,
            captured: Arc::clone(&captured),
        });
        let env = browse_dlna_via_source_dlna(
            &disp,
            "dlna-uuid-server-1",
            "uuid:server-1",
            "",
            0,
            50,
            &SourceState::Online,
        )
        .await
        .expect("dispatch ok");

        // The dispatcher saw the right shelf + verb.
        let g = captured.lock().await;
        let (shelf, verb, req_bytes) =
            g.as_ref().expect("dispatch invoked").clone();
        assert_eq!(shelf, "audio.dlna");
        assert_eq!(verb, "source.dlna.browse");
        let req: serde_json::Value =
            serde_json::from_slice(&req_bytes).unwrap();
        assert_eq!(req["service_id"], "uuid:server-1");
        assert_eq!(req["object_id"], "0"); // empty path → root

        // Response envelope: library.browse_library shape.
        assert_eq!(env["v"], 1);
        assert_eq!(env["source_id"], "dlna-uuid-server-1");
        assert_eq!(env["service_id"], "uuid:server-1");
        assert_eq!(env["stale"], false);

        // File entries carry the stable `dlna:` identity as the
        // single `uri` field. Containers carry the objectId as
        // `uri` for drill-in via library.browse_library. No
        // `stable_uri` / `stream_uri` auxiliary fields on either.
        let entries = env["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["kind"], "directory");
        assert_eq!(entries[0]["uri"], "12$0");
        assert!(!entries[0].as_object().unwrap().contains_key("stable_uri"));
        assert_eq!(entries[1]["kind"], "file");
        assert_eq!(entries[1]["uri"], "dlna:uuid:server-1/12$1");
        assert!(!entries[1].as_object().unwrap().contains_key("stable_uri"));
    }

    /// The household refusal on the safe_remove handoff leaves
    /// remove_source under its own name, not as an MPD error.
    #[tokio::test]
    async fn a_household_refusal_of_safe_remove_keeps_its_name() {
        let captured = Arc::new(Mutex::new(None));
        let disp: Arc<dyn ShelfRequestDispatcher> = Arc::new(FakeDispatcher {
            response: Vec::new(),
            error: Some(ShelfDispatchError::Refused {
                subclass: "household_policy_locked".into(),
                detail: "verb \"storage.usb.safe_remove\" touches a settings \
                         group the household policy protects"
                    .into(),
            }),
            captured: Arc::clone(&captured),
        });
        let ctx = LibraryContext::new(
            PathBuf::from("/var/lib/evo/music"),
            SourceRegistry::new(),
            Arc::new(NullAnn),
            Some(disp),
        );
        let err = remove_usb_via_safe_remove(
            &ctx,
            "usb-audio",
            &usb_record("usb-audio", "MUSIC"),
        )
        .await
        .expect_err("the refusal must surface");
        match err {
            VerbError::Refused {
                verb,
                subclass,
                reason,
            } => {
                assert_eq!(verb, "remove_source");
                assert_eq!(subclass, "household_policy_locked");
                assert!(reason.contains("household policy"), "{reason}");
            }
            other => panic!("expected VerbError::Refused, got {other:?}"),
        }
        let (shelf, verb, _) =
            captured.lock().await.clone().expect("the handoff was made");
        assert_eq!(
            (shelf.as_str(), verb.as_str()),
            ("storage.usb", "storage.usb.safe_remove")
        );
    }

    /// Any other handoff failure stays the MPD-side error it was.
    #[tokio::test]
    async fn an_unnamed_safe_remove_failure_stays_an_mpd_error() {
        let disp: Arc<dyn ShelfRequestDispatcher> = Arc::new(FakeDispatcher {
            response: Vec::new(),
            error: Some(ShelfDispatchError::SubstrateFailure {
                detail: "wire transport closed".into(),
            }),
            captured: Arc::new(Mutex::new(None)),
        });
        let ctx = LibraryContext::new(
            PathBuf::from("/var/lib/evo/music"),
            SourceRegistry::new(),
            Arc::new(NullAnn),
            Some(disp),
        );
        let err = remove_usb_via_safe_remove(
            &ctx,
            "usb-audio",
            &usb_record("usb-audio", "MUSIC"),
        )
        .await
        .expect_err("the failure must surface");
        assert!(
            matches!(&err, VerbError::Mpd { reason, .. }
                if reason.contains("wire transport closed")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn browse_dlna_maps_shelf_dispatch_error_to_verb_error() {
        let captured = Arc::new(Mutex::new(None));
        let disp: Arc<dyn ShelfRequestDispatcher> = Arc::new(FakeDispatcher {
            response: Vec::new(),
            error: Some(ShelfDispatchError::Transient {
                detail: "MediaServer unreachable".into(),
            }),
            captured,
        });
        let err = browse_dlna_via_source_dlna(
            &disp,
            "dlna-uuid-server-1",
            "uuid:server-1",
            "",
            0,
            50,
            &SourceState::Online,
        )
        .await
        .expect_err("transient must surface");
        let reason = match err {
            VerbError::Mpd { reason, .. } => reason,
            other => panic!("expected VerbError::Mpd, got {other:?}"),
        };
        assert!(reason.contains("transient"));
        assert!(reason.contains("MediaServer unreachable"));
    }

    #[tokio::test]
    async fn add_source_local_internal_registers_with_defaults() {
        let ctx = ctx();
        let res = handle_add_source(
            &ctx,
            AddSourcePayload {
                v: 1,
                display_name: "Test".to_string(),
                kind: SourceKind::LocalInternal,
                mount_path: PathBuf::from("/var/lib/evo/music/INTERNAL"),
                scan_policy: None,
                probe_cadence_ms: None,
                cloud_eager_scan_acknowledged: None,
            },
        )
        .await
        .unwrap();
        assert!(res.source_id.starts_with("test-"));
        let rec = ctx.registry.get(&res.source_id).await.unwrap();
        // Default policy for local_internal.
        assert!(matches!(
            rec.scan_policy,
            ScanPolicy::EagerIncremental { .. }
        ));
    }

    #[tokio::test]
    async fn add_source_cloud_refuses_eager_without_acknowledgement() {
        let ctx = ctx();
        let err = handle_add_source(
            &ctx,
            AddSourcePayload {
                v: 1,
                display_name: "My Drive".into(),
                kind: SourceKind::CloudGdrive {
                    account_ref: "abc".into(),
                },
                mount_path: PathBuf::from("/mnt/gdrive"),
                scan_policy: Some(ScanPolicy::EagerIncremental {
                    on_online: true,
                    on_mount_event: false,
                }),
                probe_cadence_ms: None,
                cloud_eager_scan_acknowledged: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            VerbError::CloudEagerScanRequiresAcknowledgement
        ));
    }

    #[tokio::test]
    async fn add_source_probes_a_reachable_usb_and_leaves_probing() {
        // A mid-session adopt must end in an observed state, not
        // the Probing placeholder, and must put exactly one
        // change on the bus so the sticker + count writer wakes.
        let ctx = ctx();
        let mut rx = ctx.registry.subscribe();
        let dir = tempfile::tempdir().unwrap();

        let res = handle_add_source(
            &ctx,
            AddSourcePayload {
                v: 1,
                display_name: "Audio".into(),
                kind: SourceKind::LocalUsb {
                    device_node: "/dev/disk/by-uuid/test".into(),
                    label: "STICK".into(),
                },
                mount_path: dir.path().to_path_buf(),
                scan_policy: None,
                probe_cadence_ms: None,
                cloud_eager_scan_acknowledged: None,
            },
        )
        .await
        .unwrap();

        let rec = ctx.registry.get(&res.source_id).await.unwrap();
        assert_eq!(
            rec.state.discriminant(),
            SourceState::Online.discriminant(),
            "a reachable mount must be observed Online, not left Probing",
        );

        let change = rx.try_recv().expect("exactly one state change");
        assert_eq!(change.source_id, res.source_id);
        assert_eq!(
            change.old_state.discriminant(),
            SourceState::Probing.discriminant()
        );
        assert!(
            rx.try_recv().is_err(),
            "the adopt must fire one transition, not several",
        );
    }

    #[tokio::test]
    async fn add_source_with_an_absent_mount_still_leaves_probing() {
        // A probe that fails is still an answer. Leaving the
        // source at Probing forever would mean no broadcast, and
        // no broadcast means nothing ever counts it.
        let ctx = ctx();
        let mut rx = ctx.registry.subscribe();

        let res = handle_add_source(
            &ctx,
            AddSourcePayload {
                v: 1,
                display_name: "Gone".into(),
                kind: SourceKind::LocalUsb {
                    device_node: "/dev/disk/by-uuid/absent".into(),
                    label: "GONE".into(),
                },
                mount_path: PathBuf::from(
                    "/var/lib/evo/music/USB/definitely-not-present",
                ),
                scan_policy: None,
                probe_cadence_ms: None,
                cloud_eager_scan_acknowledged: None,
            },
        )
        .await
        .unwrap();

        let rec = ctx.registry.get(&res.source_id).await.unwrap();
        assert_ne!(
            rec.state.discriminant(),
            SourceState::Probing.discriminant(),
            "a failed probe must still transition",
        );
        let change = rx.try_recv().expect("a failed probe still broadcasts");
        assert_eq!(change.source_id, res.source_id);
    }

    #[tokio::test]
    async fn add_source_cloud_defaults_to_lazy() {
        let ctx = ctx();
        let res = handle_add_source(
            &ctx,
            AddSourcePayload {
                v: 1,
                display_name: "My Drive".into(),
                kind: SourceKind::CloudGdrive {
                    account_ref: "abc".into(),
                },
                mount_path: PathBuf::from("/mnt/gdrive"),
                scan_policy: None,
                probe_cadence_ms: None,
                cloud_eager_scan_acknowledged: None,
            },
        )
        .await
        .unwrap();
        let rec = ctx.registry.get(&res.source_id).await.unwrap();
        assert!(matches!(
            rec.scan_policy,
            ScanPolicy::LazyBrowseDriven { .. }
        ));
    }

    #[test]
    fn non_removable_local_internal_variant_carries_correct_display() {
        // The catalogue invariant pin: the verb refuses on
        // LOCAL_INTERNAL_SOURCE_ID before any MPD round-trip.
        // The handler's early-return path is exercised at
        // runtime; here we pin the error variant + its display
        // shape so a contributor refactoring the early-return
        // can't accidentally drop the protection.
        let err = VerbError::NonRemovableLocalInternal;
        let msg = format!("{err}");
        assert!(msg.contains("non-removable"));
        assert!(msg.contains("audio.library.v1"));
    }

    #[tokio::test]
    async fn ensure_local_internal_registered_is_idempotent() {
        let ctx = ctx();
        ensure_local_internal_registered(&ctx).await.unwrap();
        ensure_local_internal_registered(&ctx).await.unwrap();
        let snap = ctx.registry.snapshot().await;
        let local_count = snap
            .iter()
            .filter(|r| r.id == LOCAL_INTERNAL_SOURCE_ID)
            .count();
        assert_eq!(local_count, 1);
    }

    #[tokio::test]
    async fn search_max_results_cap_clamps_above_1000() {
        // SearchLibraryPayload's default is the cap; values
        // above 1000 are clamped silently.
        let payload = SearchLibraryPayload {
            v: 1,
            query: "foo".into(),
            source_ids: None,
            include_offline: false,
            max_results: 5_000,
        };
        // The clamping happens inside the handler; we assert
        // the cap constant matches what the handler uses.
        let _ = payload;
        assert_eq!(SEARCH_MAX_RESULTS_CAP, 1000);
    }

    // ----- mpd_database_relative_path -----

    #[test]
    fn mpd_path_source_at_subdirectory_with_user_path() {
        // Local-internal floor source: mount_path =
        // /var/lib/evo/music/INTERNAL, music_directory =
        // /var/lib/evo/music. User browses "Albums/Album1".
        let mpd_path = mpd_database_relative_path(
            std::path::Path::new("/var/lib/evo/music"),
            std::path::Path::new("/var/lib/evo/music/INTERNAL"),
            "Albums/Album1",
        )
        .unwrap();
        assert_eq!(mpd_path, "INTERNAL/Albums/Album1");
    }

    #[test]
    fn mpd_path_source_at_subdirectory_root_browse() {
        // Same source, user browses the source root (empty path).
        let mpd_path = mpd_database_relative_path(
            std::path::Path::new("/var/lib/evo/music"),
            std::path::Path::new("/var/lib/evo/music/INTERNAL"),
            "",
        )
        .unwrap();
        assert_eq!(mpd_path, "INTERNAL");
    }

    #[test]
    fn mpd_path_source_equals_music_directory() {
        // Edge case: source mounts at music_directory itself.
        // The MPD-relative root is the empty string (the database
        // root path lsinfo accepts).
        let mpd_path = mpd_database_relative_path(
            std::path::Path::new("/var/lib/evo/music"),
            std::path::Path::new("/var/lib/evo/music"),
            "",
        )
        .unwrap();
        assert_eq!(mpd_path, "");
    }

    #[test]
    fn mpd_path_source_equals_music_directory_with_user_path() {
        // Source at music_directory; user browses into "Albums".
        let mpd_path = mpd_database_relative_path(
            std::path::Path::new("/var/lib/evo/music"),
            std::path::Path::new("/var/lib/evo/music"),
            "Albums",
        )
        .unwrap();
        assert_eq!(mpd_path, "Albums");
    }

    #[test]
    fn mpd_path_user_path_with_leading_slash_is_normalised() {
        // The wire contract pins POSIX `/` separators; an
        // operator-supplied leading slash collapses cleanly
        // rather than producing a double-slash join.
        let mpd_path = mpd_database_relative_path(
            std::path::Path::new("/var/lib/evo/music"),
            std::path::Path::new("/var/lib/evo/music/INTERNAL"),
            "/Albums/Album1",
        )
        .unwrap();
        assert_eq!(mpd_path, "INTERNAL/Albums/Album1");
    }

    #[test]
    fn mpd_path_usb_source_is_the_alias_leaf_not_an_absolute_path() {
        // What `find base` must be handed for a USB source. MPD
        // addresses its database relative to music_directory; the
        // absolute mount is a Bad URI to it.
        let mpd_path = mpd_database_relative_path(
            std::path::Path::new("/var/lib/evo/music"),
            std::path::Path::new("/var/lib/evo/music/USB/Audio"),
            "",
        )
        .unwrap();
        assert_eq!(mpd_path, "USB/Audio");
    }

    #[test]
    fn mpd_path_source_outside_music_directory_refuses() {
        // External mount NOT under music_directory: the helper
        // refuses with a structured error rather than emitting an
        // absolute-path lsinfo that MPD would reject.
        let err = mpd_database_relative_path(
            std::path::Path::new("/var/lib/evo/music"),
            std::path::Path::new("/mnt/external/library"),
            "",
        )
        .unwrap_err();
        assert!(
            matches!(err, VerbError::SourceOutsideMusicDirectory { .. }),
            "expected SourceOutsideMusicDirectory, got {err:?}"
        );
    }

    // ---------------------------------------------------------
    // browse pagination
    // ---------------------------------------------------------

    fn stub_entries(n: usize) -> Vec<serde_json::Value> {
        (0..n)
            .map(
                |i| serde_json::json!({"kind": "file", "uri": format!("t{i}")}),
            )
            .collect()
    }

    #[test]
    fn paginate_empty_source_returns_empty_page_and_no_next() {
        let (page, next, trunc) = paginate(&[], 0, 500);
        assert!(page.is_empty());
        assert!(next.is_none());
        assert!(!trunc);
    }

    #[test]
    fn paginate_exact_fit_returns_all_with_no_next_page() {
        let full = stub_entries(500);
        let (page, next, trunc) = paginate(&full, 0, 500);
        assert_eq!(page.len(), 500);
        assert!(next.is_none());
        assert!(!trunc);
    }

    #[test]
    fn paginate_slice_boundary_sets_next_page_correctly() {
        // 3000 entries, page_size 500 → page 0 sees 0..500,
        // truncated=true, next_page=1.
        let full = stub_entries(3000);
        let (page, next, trunc) = paginate(&full, 0, 500);
        assert_eq!(page.len(), 500);
        assert_eq!(next, Some(1));
        assert!(trunc);
        // page 5 sees the last slice (2500..3000), no next.
        let (page5, next5, trunc5) = paginate(&full, 5 * 500, 500);
        assert_eq!(page5.len(), 500);
        assert!(next5.is_none());
        assert!(!trunc5);
    }

    #[test]
    fn paginate_past_end_returns_empty_no_next() {
        let full = stub_entries(300);
        let (page, next, trunc) = paginate(&full, 500, 500);
        assert!(page.is_empty());
        assert!(next.is_none());
        assert!(!trunc);
    }

    #[test]
    fn paginate_partial_last_page_no_next() {
        // 1050 entries, page_size 500 → pages 0,1 full;
        // page 2 has 50, no next.
        let full = stub_entries(1050);
        let (page2, next, trunc) = paginate(&full, 2 * 500, 500);
        assert_eq!(page2.len(), 50);
        assert!(next.is_none());
        assert!(!trunc);
    }

    #[test]
    fn browse_hard_cap_is_the_documented_ceiling() {
        // The hard cap is contract, not convenience — if it
        // changes, the doc must change too. Pins the value
        // so a future contributor can't silently loosen it.
        assert_eq!(BROWSE_HARD_CAP, 2_000);
    }

    // `artist_fold_key` unit tests live in the shared crate
    // (`evo_device_audio_shared::artist_name`) — the crate is
    // the canonical owner of the fold rules. The tests here
    // exercise the browse-facet integration, not the fold
    // function itself.

    // -----------------------------------------------------------
    // Tile-cascade tests — `pick_directory_cover_url`. Cover
    // every terminal state of the folder cascade so a future
    // contributor cannot silently drop a tier. Tier order:
    //
    //   1. sidecar in this dir
    //   2. embedded art of representative track in this dir
    //   3. sidecar cover in first stable-sorted child dir,
    //      else first child's first track (embedded)
    //   4. fallback → honest glyph
    //
    // Folder browse NEVER emits `artist-name`. That surface is
    // a file tree; portraits belong on the artist facet, which
    // keys on the tag. See `pick_directory_cover_url`'s docs.
    // -----------------------------------------------------------

    /// File rows get the album's scan-time hash; directory rows
    /// and rows of albums without one are left exactly as they were.
    #[test]
    fn file_rows_are_stamped_and_directory_rows_are_not() {
        let idx = crate::artwork_hash::ArtworkHashIndex::default();
        idx.seed("A/One", Some("h1"));
        idx.seed("A/Bare", None);
        let rows = with_artwork_hashes(
            vec![
                json!({"kind": "file", "uri": "A/One/01.flac"}),
                json!({"kind": "file", "uri": "A/Bare/01.flac"}),
                json!({"kind": "file", "uri": "A/Unknown/01.flac"}),
                json!({"kind": "directory", "uri": "A/One"}),
            ],
            &idx,
        );
        assert_eq!(rows[0]["artwork_hash"], "h1");
        assert!(rows[1].get("artwork_hash").is_none());
        assert!(rows[2].get("artwork_hash").is_none());
        assert!(rows[3].get("artwork_hash").is_none());
    }

    #[test]
    fn tier1_self_cover_wins_when_direct_sidecar_present() {
        // Direct art at the browsed directory itself wins over
        // every later tier — the URL points at the directory
        // the operator clicked.
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let artist_dir = music_dir.join("The Beatles");
        std::fs::create_dir_all(&artist_dir).unwrap();
        std::fs::write(artist_dir.join("cover.jpg"), b"x").unwrap();
        std::fs::write(artist_dir.join("01 track.flac"), b"").unwrap();
        let url = pick_directory_cover_url("The Beatles", music_dir);
        assert!(
            url.contains("scheme=mpd-directory"),
            "Tier 1 must emit mpd-directory scheme, got {url}"
        );
        assert!(
            url.contains("The%20Beatles"),
            "Tier 1 URL must point at the browsed directory itself, got {url}"
        );
        assert!(
            !url.contains("scheme=mpd-path"),
            "Tier 1 must beat embedded-art (mpd-path) when a sidecar exists, \
             got {url}"
        );
    }

    #[test]
    fn tier2_embedded_art_track_when_no_sidecar_but_audio_present() {
        // Album folder with tracks and no sidecar — the common
        // case for operator libraries where art is embedded in
        // the tags. Emit `mpd-path?value=<self>/<first-track>`
        // and re-use artwork.local's per-track extractor.
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let album_dir = music_dir.join("Adele").join("21");
        std::fs::create_dir_all(&album_dir).unwrap();
        std::fs::write(album_dir.join("02 - Rumour Has It.flac"), b"").unwrap();
        std::fs::write(album_dir.join("01 - Rolling in the Deep.flac"), b"")
            .unwrap();
        let url = pick_directory_cover_url("Adele/21", music_dir);
        assert!(
            url.contains("scheme=mpd-path"),
            "Tier 2 must emit mpd-path scheme so artwork.local's \
             per-track extractor runs, got {url}"
        );
        assert!(
            url.contains(
                "Adele%2F21%2F01%20-%20Rolling%20in%20the%20Deep.flac"
            ),
            "Tier 2 must point at the stable-sorted first audio track \
             (basename lexicographic — '01' before '02'), got {url}"
        );
    }

    #[test]
    fn tier2_beats_child_cover_when_directory_has_audio() {
        // A directory that has BOTH audio tracks and a child
        // subdirectory with a sidecar cover: Tier 2 (embedded)
        // wins because the tracks describe this directory itself
        // (album folder with a bonus-tracks child, hi-res
        // variants, etc.). The child cover speaks for the child,
        // not for this folder.
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let album_dir = music_dir.join("Album");
        let bonus = album_dir.join("Bonus");
        std::fs::create_dir_all(&bonus).unwrap();
        std::fs::write(album_dir.join("01 track.flac"), b"").unwrap();
        std::fs::write(bonus.join("cover.jpg"), b"bonus").unwrap();
        let url = pick_directory_cover_url("Album", music_dir);
        assert!(
            url.contains("scheme=mpd-path"),
            "Tier 2 wins over Tier 3 when the directory owns tracks, \
             got {url}"
        );
        assert!(
            !url.contains("Bonus"),
            "picked URL must not point at the child directory, got {url}"
        );
    }

    #[test]
    fn container_folder_shows_a_child_album_sleeve() {
        // Folder browse is a file tree. A directory with child
        // albums and no tracks of its own is a container —
        // possibly an artist, but just as possibly a
        // multi-artist collaboration, a label or series, a box
        // set or a genre bucket. The honest picture of a
        // container is the music inside it.
        //
        // Emitting `artist-name` here instead asked a provider
        // for a person who does not exist, spending the
        // rate-limited budget once per container on every first
        // paint and painting a glyph on folders that visibly
        // contain records.
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let artist_dir = music_dir.join("The Beatles");
        let abbey = artist_dir.join("Abbey Road");
        let revolver = artist_dir.join("Revolver");
        std::fs::create_dir_all(&abbey).unwrap();
        std::fs::create_dir_all(&revolver).unwrap();
        std::fs::write(abbey.join("cover.jpg"), b"abbey").unwrap();
        let url = pick_directory_cover_url("The Beatles", music_dir);
        assert!(
            url.contains("scheme=mpd-directory"),
            "container must point at the child carrying art, got {url}"
        );
        assert!(
            url.contains("Abbey%20Road"),
            "container must show the child album's sleeve, got {url}"
        );
        assert!(
            !url.contains("artist-name"),
            "folder browse must never emit a portrait lookup, got {url}"
        );
    }

    /// The collaboration / label case from the field: a folder
    /// name that is not one artist must still show its music,
    /// not start a doomed portrait cascade.
    #[test]
    fn collaboration_and_label_folders_show_their_music() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        for container in [
            "First Artist and Second Artist and Third Artist",
            "Example Label Series",
        ] {
            let dir = music_dir.join(container);
            let child = dir.join("Collaboration Single");
            std::fs::create_dir_all(&child).unwrap();
            std::fs::write(child.join("cover.jpg"), b"c").unwrap();
            let url = pick_directory_cover_url(container, music_dir);
            assert!(
                !url.contains("artist-name"),
                "{container} is a container, not a person: got {url}"
            );
            assert!(
                url.contains("Collaboration%20Single"),
                "{container} must show the record it contains: got {url}"
            );
        }
    }

    /// The shape that defeated a one-level scan: the container's
    /// child is itself a container. `Artist / Album (Deluxe) /
    /// Disc 1 / tracks` has no sidecar and no tracks at either of
    /// the first two levels, so a flat child scan found nothing
    /// and painted a glyph on a folder whose album art is
    /// plainly visible one click in.
    #[test]
    fn container_finds_art_nested_below_a_multi_disc_child() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let disc = music_dir
            .join("Container Name")
            .join("Album (Deluxe Edition)")
            .join("Disc 1");
        std::fs::create_dir_all(&disc).unwrap();
        std::fs::write(disc.join("01 - Track.flac"), b"x").unwrap();
        let url = pick_directory_cover_url("Container Name", music_dir);
        assert!(
            url.contains("Disc%201") && url.contains("scheme=mpd-path"),
            "must descend past the multi-disc child, got {url}"
        );
        assert!(!url.contains("artist-name"), "got {url}");
    }

    /// A sidecar one level down beats embedded art two levels
    /// down: nearest art wins, and at equal depth the album's own
    /// declared cover beats a tag parse.
    #[test]
    fn nearest_art_wins_over_deeper_art() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let root = music_dir.join("Container Name");
        let shallow = root.join("A Album");
        let deep = root.join("B Album").join("Disc 1");
        std::fs::create_dir_all(&shallow).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(shallow.join("cover.jpg"), b"c").unwrap();
        std::fs::write(deep.join("01 - Track.flac"), b"x").unwrap();
        let url = pick_directory_cover_url("Container Name", music_dir);
        assert!(
            url.contains("A%20Album") && url.contains("scheme=mpd-directory"),
            "shallower sidecar must win, got {url}"
        );
    }

    /// Depth must NOT defeat the search. A long narrow chain is
    /// one directory read per level, and real libraries nest far
    /// deeper than any fixed cap would allow — archival and
    /// box-set layouts especially. A depth limit would blind the
    /// search to exactly the trees that need it while saving
    /// nothing, because breadth is what costs.
    #[test]
    fn container_scan_follows_a_deeply_nested_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let mut p = music_dir.join("Container Name");
        for i in 0..120 {
            p = p.join(format!("level{i}"));
        }
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("01 - Track.flac"), b"x").unwrap();
        let url = pick_directory_cover_url("Container Name", music_dir);
        assert!(
            url.contains("scheme=mpd-path") && url.contains("level119"),
            "a 120-level narrow chain must still be searched, got {url}"
        );
    }

    /// Breadth is bounded. A tree wide enough to exhaust the work
    /// budget ends at the glyph rather than walking the
    /// filesystem during a browse paint.
    #[test]
    fn container_scan_is_work_bounded_on_wide_trees() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let root = music_dir.join("Container Name");
        // Well past the budget, all empty, so the search can
        // never succeed and must terminate on the cap.
        for i in 0..(CONTAINER_SCAN_MAX_DIRS + 50) {
            std::fs::create_dir_all(root.join(format!("child{i:04}"))).unwrap();
        }
        let url = pick_directory_cover_url("Container Name", music_dir);
        assert!(
            url.contains("scheme=mpd-directory")
                && url.contains("Container%20Name"),
            "exhausting the budget must fall back to the glyph, got {url}"
        );
    }

    /// No child sidecar, but a child holds tracks — fall back to
    /// that child's first track so embedded art can surface
    /// rather than dropping straight to a glyph.
    #[test]
    fn container_falls_back_to_a_child_track_for_embedded_art() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let child = music_dir.join("Box Set").join("Disc 1");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(child.join("01 - Track.flac"), b"x").unwrap();
        let url = pick_directory_cover_url("Box Set", music_dir);
        assert!(url.contains("scheme=mpd-path"), "got {url}");
        assert!(url.contains("Disc%201"), "got {url}");
        assert!(!url.contains("artist-name"), "got {url}");
    }

    #[test]
    fn container_child_pick_is_stable_across_browses() {
        // Two children both carry covers; the alphabetically
        // first wins every time so `browse_cache` stays
        // coherent across repeat browses.
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let artist_dir = music_dir.join("Dire Straits");
        let brothers = artist_dir.join("Brothers in Arms");
        let money = artist_dir.join("Money for Nothing");
        std::fs::create_dir_all(&brothers).unwrap();
        std::fs::create_dir_all(&money).unwrap();
        std::fs::write(brothers.join("cover.jpg"), b"a").unwrap();
        std::fs::write(money.join("cover.jpg"), b"b").unwrap();
        let first = pick_directory_cover_url("Dire Straits", music_dir);
        let second = pick_directory_cover_url("Dire Straits", music_dir);
        assert_eq!(first, second, "repeat browses must agree");
        assert!(first.contains("Brothers%20in%20Arms"), "got {first}");
    }

    #[test]
    fn container_with_no_child_art_falls_to_the_glyph() {
        // Children exist but none carries a sidecar and none
        // holds tracks, so there is no music to show. The tile
        // renders the honest glyph.
        //
        // This tier previously emitted `artist-name` on the
        // basename. Folder browse is a file tree, and "has
        // children, has no files" does not identify an artist —
        // a multi-artist collaboration folder, a label or series
        // directory, a box set and the source root all match it.
        // Asking a provider for a portrait of such a string is a
        // guaranteed miss that still spends the rate-limited
        // budget, once per container, on every first paint of a
        // browse. Portraits are the artist facet's job, keyed on
        // the tag rather than on a directory name.
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let container = music_dir.join("Container Name");
        std::fs::create_dir_all(container.join("First Album")).unwrap();
        std::fs::create_dir_all(container.join("Second Album")).unwrap();
        let url = pick_directory_cover_url("Container Name", music_dir);
        assert!(
            !url.contains("artist-name"),
            "folder browse must never emit a portrait lookup, got {url}"
        );
        assert!(
            url.contains("scheme=mpd-directory")
                && url.contains("Container%20Name"),
            "fallback addresses the folder itself, got {url}"
        );
    }

    #[test]
    fn nested_container_never_emits_a_portrait_lookup() {
        // A nested container is still a container. Whatever the
        // path depth, folder browse does not ask for a portrait.
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let nested = music_dir.join("Genre").join("Container Name");
        std::fs::create_dir_all(nested.join("First Album")).unwrap();
        let url = pick_directory_cover_url("Genre/Container Name", music_dir);
        assert!(
            !url.contains("artist-name"),
            "nested container must not emit a portrait lookup, got {url}"
        );
    }

    #[test]
    fn fallback_when_no_tracks_no_children_no_cover() {
        // Empty leaf directory — no sidecar, no audio, no
        // children. Fall back to Tier 1 URL and let the
        // resolver return `not_found` for the honest glyph.
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let empty = music_dir.join("Empty Album");
        std::fs::create_dir_all(&empty).unwrap();
        let url = pick_directory_cover_url("Empty Album", music_dir);
        assert!(
            url.contains("scheme=mpd-directory"),
            "fallback must emit mpd-directory, got {url}"
        );
        assert!(
            url.contains("Empty%20Album"),
            "fallback URL points at the browsed directory, got {url}"
        );
        assert!(
            !url.contains("scheme=artist-name"),
            "fallback must NOT fire artist-name for a folder with no \
             children, got {url}"
        );
        assert!(
            !url.contains("scheme=mpd-path"),
            "fallback must NOT fire embedded-art for a folder with no \
             tracks, got {url}"
        );
    }

    #[test]
    fn repeated_calls_are_deterministic() {
        // Repeat browse must serve the same URL — the picked
        // URL is cached in `browse_cache`, and only holds if
        // the picker is deterministic. Two identical picks in
        // sequence must produce byte-identical URLs.
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let artist_dir = music_dir.join("Nirvana");
        std::fs::create_dir_all(artist_dir.join("In Utero")).unwrap();
        std::fs::create_dir_all(artist_dir.join("Nevermind")).unwrap();
        std::fs::write(artist_dir.join("Nevermind").join("cover.jpg"), b"n")
            .unwrap();
        std::fs::write(artist_dir.join("In Utero").join("cover.jpg"), b"i")
            .unwrap();
        let a = pick_directory_cover_url("Nirvana", music_dir);
        let b = pick_directory_cover_url("Nirvana", music_dir);
        assert_eq!(a, b, "identical inputs must produce identical URLs");
        assert!(
            a.contains("In%20Utero"),
            "stable sort picks 'In Utero' before 'Nevermind', got {a}"
        );
    }

    #[test]
    fn root_browse_paths_join_correctly() {
        // Browsing the DB root produces mpd_relative_path = ""
        // for the entry. The joined filesystem path is
        // music_directory itself; child join must produce
        // `Beatles` (no leading slash).
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let beatles = music_dir.join("Beatles");
        std::fs::create_dir_all(&beatles).unwrap();
        std::fs::write(beatles.join("cover.jpg"), b"c").unwrap();
        // A hypothetical root-level directory tile with the
        // basename "Beatles"; the tile emitter would call
        // pick_directory_cover_url("Beatles", music_dir) — the
        // Tier 1 case. Confirmed by the earlier tier1 test;
        // this test guards the Tier 2 child-join for empty
        // parent (rare in practice but not impossible).
        // Represent the empty-parent case by picking a synthetic
        // "" mpd_relative_path with a child cover.
        std::fs::write(music_dir.join("root-cover.jpg"), b"root").unwrap();
        let url = pick_directory_cover_url("", music_dir);
        assert!(
            url.contains("scheme=mpd-directory"),
            "root-with-direct-art picks Tier 1, got {url}"
        );
    }
}

#[cfg(test)]
mod artist_image_container_tests {
    use super::*;

    /// A container folder carrying an operator's `artist*.*` shows
    /// it. Before, tier 1 matched cover files only, so such a
    /// folder found nothing and descended to a child album's
    /// sleeve — or drew a glyph — while the picture the operator
    /// had put there by hand sat unused.
    #[test]
    fn container_with_an_artist_image_addresses_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let dir = music_dir.join("Container Name");
        std::fs::create_dir_all(dir.join("First Album")).unwrap();
        std::fs::write(dir.join("artist.jpg"), b"a").unwrap();
        std::fs::write(dir.join("First Album").join("cover.jpg"), b"c")
            .unwrap();
        let url = pick_directory_cover_url("Container Name", music_dir);
        assert!(
            url.contains("scheme=mpd-directory")
                && url.contains("Container%20Name"),
            "folder must address itself, got {url}"
        );
        assert!(
            !url.contains("First%20Album"),
            "must not borrow the child sleeve when it has its own \
             artist image, got {url}"
        );
    }

    /// Case must not matter — the operator's filesystem may or may
    /// not preserve it.
    #[test]
    fn container_artist_image_is_case_insensitive() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path();
        let dir = music_dir.join("Container Name");
        std::fs::create_dir_all(dir.join("First Album")).unwrap();
        std::fs::write(dir.join("ARTIST2.PNG"), b"a").unwrap();
        let url = pick_directory_cover_url("Container Name", music_dir);
        assert!(url.contains("Container%20Name"), "got {url}");
        assert!(!url.contains("First%20Album"), "got {url}");
    }
}

#[cfg(test)]
mod search_tests {
    //! One query, one ranked list — pinned against a mock MPD, a
    //! registry of every source kind, and a mock DLNA peer.

    use super::*;
    use crate::playback_supervisor::test_mock::{
        short_timeouts, spawn_mock_mpd, CapturingSubjectAnnouncer,
        ConnBehaviour,
    };
    use crate::source_registry::{ScanPolicy, SourceRecord, SourceRegistry};
    use evo_plugin_sdk::contract::{ShelfDispatchError, SubjectAnnouncer};
    use std::collections::BTreeMap;

    const LOCAL_HIT: &str = "INTERNAL/Low/trust.flac";
    const USB_HIT: &str = "USB/Stick/song trust.flac";
    const NOWHERE_HIT: &str = "Other/elsewhere trust.flac";
    const NAS_OFF_HIT: &str = "NAS/Box/trust at sea.flac";
    const MISS: &str = "INTERNAL/Low/other.flac";

    /// A DLNA peer with a small tree under service `svc-1`: the
    /// root holds one container and one matching item; the
    /// container holds one matching and one non-matching item.
    /// Service `svc-fail` refuses every browse. Service
    /// `svc-deep` answers every container with another container
    /// and a matching item, for ever. `refuse_next` makes the next
    /// browses fail whatever the service, the way the steward
    /// refuses a plugin's requests while it is starting.
    #[derive(Default)]
    struct TreeDispatcher {
        browses: std::sync::Mutex<Vec<String>>,
        refusals: std::sync::atomic::AtomicUsize,
    }

    impl TreeDispatcher {
        fn refuse_next(&self, browses: usize) {
            self.refusals
                .store(browses, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl ShelfRequestDispatcher for TreeDispatcher {
        fn dispatch<'a>(
            &'a self,
            _shelf: &'a str,
            request_type: &'a str,
            payload: Vec<u8>,
            _instance_id: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<u8>, ShelfDispatchError>,
                    > + Send
                    + 'a,
            >,
        > {
            let req: serde_json::Value =
                serde_json::from_slice(&payload).unwrap_or_default();
            let service = req["service_id"].as_str().unwrap_or("").to_string();
            let object = req["object_id"].as_str().unwrap_or("0").to_string();
            self.browses
                .lock()
                .unwrap()
                .push(format!("{request_type} {service} {object}"));
            let refused = self
                .refusals
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |left| left.checked_sub(1),
                )
                .is_ok();
            Box::pin(async move {
                if refused {
                    return Err(ShelfDispatchError::SubstrateFailure {
                        detail: "not taking requests yet".to_string(),
                    });
                }
                if service == "svc-fail" {
                    return Err(ShelfDispatchError::NoPluginOnShelf {
                        shelf: "audio.dlna".to_string(),
                    });
                }
                // A media server shaped like Plex: video, music and
                // photo trees, and pseudo-containers that will not browse.
                if service == "svc-plex" {
                    let dir = |name: &str, id: &str| json!({ "kind": "directory", "name": name, "path": id, "uri": id });
                    let item = |title: &str, id: &str| json!({ "kind": "item", "name": title, "title": title, "path": id, "uri": format!("dlna:svc-plex/{id}") });
                    let entries = match object.as_str() {
                        "0" => vec![
                            dir("Video", "v"),
                            dir("Music", "m"),
                            dir("Photos", "p"),
                        ],
                        "v" => vec![
                            dir("Watch Later", "wl"),
                            dir("Recommended", "rec"),
                            dir("Archive", "arch0"),
                        ],
                        "m" => vec![
                            dir("Family Music", "fm"),
                            dir("Pacanki's Music", "pm"),
                            dir("Music Queue", "mq"),
                            dir("Music Recommendations", "mr"),
                        ],
                        "fm" => vec![
                            item("Blue Monday trust", "bm"),
                            dir("Recently Added", "ra"),
                            dir("Broken", "br"),
                        ],
                        "pm" => vec![dir("Recently Added", "ra")],
                        "ra" => vec![
                            item("Blue Monday trust", "bm"),
                            item("Another trust", "at"),
                        ],
                        "p" => vec![dir("Photo Queue", "pq")],
                        id if id.starts_with("arch") => {
                            let n: usize = id[4..].parse().unwrap_or(0);
                            vec![
                                dir("Archive", &format!("arch{}", n + 1)),
                                item("Home trust video", &format!("hv{n}")),
                            ]
                        }
                        // wl, rec, mq, mr, pq: pseudo-containers.
                        _ => {
                            return Err(ShelfDispatchError::Permanent {
                                detail: "soap: HTTP 500 Internal Server Error"
                                    .to_string(),
                            })
                        }
                    };
                    let body = json!({
                        "v": 1, "status": "ok", "service_id": service,
                        "path": object, "entries": entries,
                        "page": 0, "page_size": 100, "total": 2,
                        "truncated": false, "next_page": null,
                    });
                    return Ok(serde_json::to_vec(&body).unwrap());
                }
                // Hits that match "autumn" in each way the score knows.
                if service == "svc-rank" {
                    let it = |title: &str,
                              artist: Option<&str>,
                              album: Option<&str>,
                              id: &str| {
                        let mut v = json!({ "kind": "item", "name": title, "title": title, "path": id, "uri": format!("dlna:svc-rank/{id}") });
                        if let Some(a) = artist {
                            v["artist"] = json!(a);
                        }
                        if let Some(a) = album {
                            v["album"] = json!(a);
                        }
                        v
                    };
                    let entries = vec![
                        it("Zzz", None, Some("Autumn Songs"), "album"),
                        it("Other", Some("Autumn Band"), None, "artist"),
                        it("Last Autumn", None, None, "contains"),
                        it("Autumn Leaves", None, None, "prefix"),
                        it("Autumn", None, None, "exact"),
                    ];
                    let body = json!({
                        "v": 1, "status": "ok", "service_id": service,
                        "path": object, "entries": entries,
                        "page": 0, "page_size": 100, "total": 5,
                        "truncated": false, "next_page": null,
                    });
                    return Ok(serde_json::to_vec(&body).unwrap());
                }
                // One hit that ties the USB hit's score.
                if service == "svc-tie" {
                    let entries = vec![
                        json!({ "kind": "item", "name": "the trust", "title": "the trust", "path": "t", "uri": "dlna:svc-tie/t" }),
                    ];
                    let body = json!({
                        "v": 1, "status": "ok", "service_id": service,
                        "path": object, "entries": entries,
                        "page": 0, "page_size": 100, "total": 1,
                        "truncated": false, "next_page": null,
                    });
                    return Ok(serde_json::to_vec(&body).unwrap());
                }
                let entries = if service == "svc-deep" {
                    vec![
                        json!({ "kind": "directory", "name": "deeper", "path": format!("{object}/d"), "uri": format!("{object}/d") }),
                        json!({ "kind": "item", "name": "Trust forever", "path": format!("{object}/i"), "uri": format!("dlna:svc-deep/{object}/i") }),
                    ]
                } else if object == "0" {
                    vec![
                        json!({ "kind": "directory", "name": "Albums", "path": "c1", "uri": "c1" }),
                        json!({ "kind": "item", "name": "Trust (live)", "path": "i1", "uri": "dlna:svc-1/i1" }),
                    ]
                } else if object == "c1" {
                    vec![
                        json!({ "kind": "item", "name": "Words", "title": "Words", "album": "Trust", "path": "i2", "uri": "dlna:svc-1/i2" }),
                        json!({ "kind": "item", "name": "Nothing here", "path": "i3", "uri": "dlna:svc-1/i3" }),
                    ]
                } else {
                    Vec::new()
                };
                let body = json!({
                    "v": 1, "status": "ok", "service_id": service,
                    "path": object, "entries": entries,
                    "page": 0, "page_size": 100, "total": 2,
                    "truncated": false, "next_page": null,
                });
                Ok(serde_json::to_vec(&body).unwrap())
            })
        }
    }

    fn record(
        id: &str,
        kind: SourceKind,
        mount: &str,
        state: SourceState,
    ) -> SourceRecord {
        SourceRecord {
            id: id.into(),
            display_name: id.into(),
            kind,
            mount_path: PathBuf::from(mount),
            mpd_storage_name: None,
            state,
            last_seen_online_at_ms: Some(1),
            probe_cadence_ms: 60_000,
            scan_policy: ScanPolicy::EagerIncremental {
                on_online: true,
                on_mount_event: false,
            },
            track_count: 0,
            track_count_available: 0,
            last_scan_at_ms: None,
        }
    }

    struct Harness {
        ctx: LibraryContext,
        conn: MpdConnection,
        commands: Arc<std::sync::Mutex<Vec<String>>>,
        dispatcher: Arc<TreeDispatcher>,
    }

    async fn harness(extra: Vec<SourceRecord>) -> Harness {
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        // USB before local in MPD's own order, so rank is seen to
        // win over the order MPD answered in.
        let (endpoint, _mock) =
            spawn_mock_mpd(vec![ConnBehaviour::StoredPlaylists {
                commands: Arc::clone(&commands),
                playlists: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
                library: vec![(
                    String::new(),
                    Vec::new(),
                    vec![
                        USB_HIT.to_string(),
                        NAS_OFF_HIT.to_string(),
                        NOWHERE_HIT.to_string(),
                        LOCAL_HIT.to_string(),
                        MISS.to_string(),
                    ],
                )],
                queue: Vec::new(),
            }])
            .await;
        let conn =
            MpdConnection::connect_with_timeouts(endpoint, short_timeouts())
                .await
                .unwrap();
        let registry = SourceRegistry::new();
        let m = "/m";
        registry
            .upsert(record(
                "local-internal",
                SourceKind::LocalInternal,
                "/m/INTERNAL",
                SourceState::Online,
            ))
            .await;
        registry
            .upsert(record(
                "usb-1",
                SourceKind::LocalUsb {
                    device_node: "/dev/sda1".into(),
                    label: "Stick".into(),
                },
                "/m/USB/Stick",
                SourceState::Online,
            ))
            .await;
        registry
            .upsert(record(
                "nas-off",
                SourceKind::NetworkNasSmb {
                    server: "box".into(),
                    share: "music".into(),
                    username: "u".into(),
                },
                "/m/NAS/Box",
                SourceState::Offline {
                    reason: "gone".into(),
                    since_ms: 1,
                },
            ))
            .await;
        for r in extra {
            registry.upsert(r).await;
        }
        let dispatcher = Arc::new(TreeDispatcher::default());
        let ctx = LibraryContext::new(
            PathBuf::from(m),
            registry,
            Arc::new(CapturingSubjectAnnouncer::default())
                as Arc<dyn SubjectAnnouncer>,
            Some(Arc::clone(&dispatcher) as Arc<dyn ShelfRequestDispatcher>),
        );
        Harness {
            ctx,
            conn,
            commands,
            dispatcher,
        }
    }

    fn dlna(id: &str, service: &str) -> SourceRecord {
        record(
            id,
            SourceKind::NetworkDlna {
                service_id: service.into(),
                control_url: String::new(),
                base_url: String::new(),
            },
            "/nowhere",
            SourceState::Online,
        )
    }

    /// Index every DLNA source in the registry, as the worker does,
    /// with no pause between browses.
    async fn index_all(h: &Harness) {
        for record in h.ctx.registry.snapshot().await {
            crate::dlna_index::refresh_source(
                &h.ctx,
                &record,
                Duration::ZERO,
                1_000,
            )
            .await;
        }
    }

    fn browses_of(h: &Harness) -> Vec<String> {
        h.dispatcher
            .browses
            .lock()
            .unwrap()
            .iter()
            .map(|b| b.rsplit(' ').next().unwrap().to_string())
            .collect()
    }

    fn cloud(id: &str) -> SourceRecord {
        record(
            id,
            SourceKind::CloudGdrive {
                account_ref: "acct".into(),
            },
            "/nowhere",
            SourceState::Online,
        )
    }

    async fn search(
        h: &mut Harness,
        include_offline: bool,
    ) -> serde_json::Value {
        handle_search_library(
            &h.ctx,
            &mut h.conn,
            SearchLibraryPayload {
                v: 1,
                query: "trust".into(),
                source_ids: None,
                include_offline,
                max_results: 50,
            },
        )
        .await
        .unwrap()
    }

    fn stamps(v: &serde_json::Value) -> Vec<(String, serde_json::Value)> {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["uri"].as_str().unwrap().to_string(),
                    r["source_id"].clone(),
                )
            })
            .collect()
    }

    /// MPD is searched once for every source it serves, and each
    /// hit carries the one source whose mount it lies under; a
    /// hit under no registered source is stamped with none.
    #[tokio::test]
    async fn one_mpd_search_stamps_each_hit_once() {
        let mut h = harness(vec![]).await;
        let v = search(&mut h, false).await;
        let searches = h
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("search "))
            .count();
        assert_eq!(searches, 1, "one MPD search, not one per source");
        let s = stamps(&v);
        assert_eq!(
            s,
            // Ranked by match: the title "trust" is exact, "song trust"
            // contains it, and the file under no source has no title.
            vec![
                (LOCAL_HIT.to_string(), json!("local-internal")),
                (USB_HIT.to_string(), json!("usb-1")),
                (NOWHERE_HIT.to_string(), serde_json::Value::Null),
            ],
            "{v}"
        );
        assert!(v["stale_sources"].as_array().unwrap().is_empty(), "{v}");
    }

    /// The list is one list, ranked by how well each hit matches,
    /// across every source: the title "trust" exactly (local, 100),
    /// a DLNA title starting with it (80), a USB title containing it
    /// (60), a DLNA album match (30), a file that matched only on its
    /// own name (20). The cloud source is named, not listed.
    #[tokio::test]
    async fn the_list_is_ranked_by_match_across_sources() {
        let mut h =
            harness(vec![dlna("dlna-1", "svc-1"), cloud("cloud-1")]).await;
        index_all(&h).await;
        let v = search(&mut h, false).await;
        let ids: Vec<serde_json::Value> =
            stamps(&v).into_iter().map(|(_, id)| id).collect();
        assert_eq!(
            ids,
            vec![
                json!("local-internal"),
                json!("dlna-1"),
                json!("usb-1"),
                json!("dlna-1"),
                serde_json::Value::Null,
            ],
            "{v}"
        );
        assert_eq!(v["stale_sources"], json!(["cloud-1"]), "{v}");
    }

    /// Hits that score alike keep the source order: local, then USB
    /// and NAS, then DLNA, then cloud. The USB title "song trust" and
    /// the DLNA title "the trust" both contain the query.
    #[tokio::test]
    async fn hits_that_tie_stay_in_source_order() {
        let mut h = harness(vec![dlna("dlna-tie", "svc-tie")]).await;
        index_all(&h).await;
        let v = search(&mut h, false).await;
        let ids: Vec<serde_json::Value> =
            stamps(&v).into_iter().map(|(_, id)| id).collect();
        assert_eq!(
            ids,
            vec![
                json!("local-internal"),
                json!("usb-1"),
                json!("dlna-tie"),
                serde_json::Value::Null,
            ],
            "{v}"
        );
    }

    async fn search_for(
        h: &mut Harness,
        query: &str,
        max_results: u32,
    ) -> serde_json::Value {
        handle_search_library(
            &h.ctx,
            &mut h.conn,
            SearchLibraryPayload {
                v: 1,
                query: query.into(),
                source_ids: Some(vec!["dlna-rank".into()]),
                include_offline: false,
                max_results,
            },
        )
        .await
        .unwrap()
    }

    /// The score order, from one source that lists the hits worst
    /// first: exact title 100, title prefix 80, title contains 60,
    /// artist 40, album 30. The exact title is above its album-mates.
    #[tokio::test]
    async fn the_exact_title_is_above_the_title_prefix_contains_artist_and_album(
    ) {
        let mut h = harness(vec![dlna("dlna-rank", "svc-rank")]).await;
        index_all(&h).await;
        let v = search_for(&mut h, "autumn", 50).await;
        let order: Vec<String> =
            stamps(&v).into_iter().map(|(uri, _)| uri).collect();
        assert_eq!(
            order,
            vec![
                "dlna:svc-rank/exact",
                "dlna:svc-rank/prefix",
                "dlna:svc-rank/contains",
                "dlna:svc-rank/artist",
                "dlna:svc-rank/album",
            ],
            "{v}"
        );
    }

    /// The list is cut after it is ranked: the best match survives a
    /// cut that would have dropped it in the order the server listed.
    #[tokio::test]
    async fn the_cut_comes_after_the_ranking() {
        let mut h = harness(vec![dlna("dlna-rank", "svc-rank")]).await;
        index_all(&h).await;
        let v = search_for(&mut h, "autumn", 2).await;
        let order: Vec<String> =
            stamps(&v).into_iter().map(|(uri, _)| uri).collect();
        assert_eq!(
            order,
            vec!["dlna:svc-rank/exact", "dlna:svc-rank/prefix"],
            "{v}"
        );
        assert_eq!(v["truncated"], json!(true), "{v}");
    }

    /// Pure scores, so a change to a weight is a failing line here.
    #[test]
    fn the_scores_are_the_ruled_ones() {
        let t =
            |title: &str| json!({ "title": title, "uri": "INTERNAL/x/y.flac" });
        assert_eq!(search_score(&t("Autumn"), "autumn"), 100);
        assert_eq!(search_score(&t("Autumn Leaves"), "autumn"), 80);
        assert_eq!(search_score(&t("Last Autumn"), "autumn"), 60);
        assert_eq!(
            search_score(
                &json!({ "title": "x", "artist": "The Autumn", "uri": "a/b.flac" }),
                "autumn"
            ),
            40
        );
        assert_eq!(
            search_score(
                &json!({ "title": "x", "album": "Autumn", "uri": "a/b.flac" }),
                "autumn"
            ),
            30
        );
        assert_eq!(
            search_score(
                &json!({ "uri": "INTERNAL/autumn/01.flac", "name": "01.flac" }),
                "autumn"
            ),
            0,
            "a folder name is not the file's own name"
        );
        assert_eq!(
            search_score(&json!({ "uri": "INTERNAL/a/autumn.flac" }), "autumn"),
            20
        );
        // A DLNA item's name is its title.
        assert_eq!(
            search_score(
                &json!({ "name": "Autumn", "uri": "dlna:s/1" }),
                "autumn"
            ),
            100
        );
        assert_eq!(search_score(&t("anything"), ""), 0);
    }

    /// A search never walks a media server and never waits on one: a
    /// source with no index yet is named stale, the local and USB
    /// hits are answered at once, and no browse is made.
    #[tokio::test]
    async fn a_search_never_walks_and_a_cold_source_is_named_stale() {
        let mut h = harness(vec![dlna("dlna-plex", "svc-plex")]).await;
        let v = search(&mut h, false).await;
        assert!(h.dispatcher.browses.lock().unwrap().is_empty(), "no walk");
        assert_eq!(v["stale_sources"], json!(["dlna-plex"]), "{v}");
        assert!(
            stamps(&v).iter().any(|(_, id)| id == "local-internal"),
            "the local hits are still answered: {v}"
        );
    }

    /// Once the source is indexed, its music is in the list with no
    /// browse made by the search, and the source is not stale: the
    /// index is the music tree, whole.
    #[tokio::test]
    async fn a_warm_source_answers_from_the_index_with_no_browse() {
        let mut h = harness(vec![dlna("dlna-plex", "svc-plex")]).await;
        index_all(&h).await;
        let before = h.dispatcher.browses.lock().unwrap().len();
        let v = search(&mut h, false).await;
        assert_eq!(h.dispatcher.browses.lock().unwrap().len(), before);
        let plex: Vec<String> = stamps(&v)
            .into_iter()
            .filter(|(_, id)| id == "dlna-plex")
            .map(|(uri, _)| uri)
            .collect();
        assert!(
            plex.contains(&"dlna:svc-plex/bm".to_string())
                && plex.contains(&"dlna:svc-plex/at".to_string()),
            "{plex:?}"
        );
    }

    /// Music is walked first, and the video and photo trees and the
    /// pseudo-containers are not entered at all.
    #[tokio::test]
    async fn music_is_walked_first_and_video_and_photo_are_not_entered() {
        let h = harness(vec![dlna("dlna-plex", "svc-plex")]).await;
        index_all(&h).await;
        let order = browses_of(&h);
        assert_eq!(&order[..3], &["0", "m", "fm"], "{order:?}");
        for never in ["v", "p", "wl", "rec", "mq", "mr", "pq", "arch0"] {
            assert!(
                !order.iter().any(|o| o == never),
                "{never} must not be browsed: {order:?}"
            );
        }
    }

    /// A container that will not browse is skipped and the walk goes
    /// on: the items found before and after it are indexed, the
    /// source is named stale because the walk was partial, and a
    /// container reached by two routes is browsed once.
    #[tokio::test]
    async fn a_container_that_will_not_browse_is_skipped_and_the_rest_is_indexed(
    ) {
        let mut h = harness(vec![dlna("dlna-plex", "svc-plex")]).await;
        index_all(&h).await;
        let order = browses_of(&h);
        assert!(order.iter().any(|o| o == "br"), "the broken one was tried");
        assert_eq!(
            order.iter().filter(|o| *o == "ra").count(),
            1,
            "reached through Family Music and Pacanki's Music, browsed once: {order:?}"
        );
        let v = search(&mut h, false).await;
        assert_eq!(v["stale_sources"], json!(["dlna-plex"]), "{v}");
        let plex: Vec<String> = stamps(&v)
            .into_iter()
            .filter(|(_, id)| id == "dlna-plex")
            .map(|(uri, _)| uri)
            .collect();
        assert_eq!(
            plex.iter().filter(|u| *u == "dlna:svc-plex/bm").count(),
            1,
            "an item reached twice is one hit: {plex:?}"
        );
        assert!(plex.contains(&"dlna:svc-plex/at".to_string()), "{plex:?}");
    }

    /// A tree bigger than the walk's budget is indexed as far as the
    /// walk got, and the source is named stale.
    #[tokio::test]
    async fn a_bottomless_tree_is_indexed_as_far_as_the_budget_and_named_stale()
    {
        let mut h = harness(vec![dlna("dlna-deep", "svc-deep")]).await;
        for record in h.ctx.registry.snapshot().await {
            crate::dlna_index::refresh_source(
                &h.ctx,
                &record,
                Duration::ZERO,
                32,
            )
            .await;
        }
        assert_eq!(h.dispatcher.browses.lock().unwrap().len(), 32);
        let v = search(&mut h, false).await;
        let hits = stamps(&v)
            .iter()
            .filter(|(_, id)| id == "dlna-deep")
            .count();
        assert_eq!(hits, 32, "one item per browse, then stop: {v}");
        assert_eq!(v["stale_sources"], json!(["dlna-deep"]), "{v}");
    }

    /// The walk is paced: a pause between browses.
    #[tokio::test]
    async fn the_walk_pauses_between_browses() {
        let h = harness(vec![dlna("dlna-1", "svc-1")]).await;
        let started = std::time::Instant::now();
        for record in h.ctx.registry.snapshot().await {
            crate::dlna_index::refresh_source(
                &h.ctx,
                &record,
                Duration::from_millis(60),
                100,
            )
            .await;
        }
        // Two browses, one pause between them.
        assert!(
            started.elapsed() >= Duration::from_millis(55),
            "paced: {:?}",
            started.elapsed()
        );
    }

    /// A cold search asks the worker, and the worker indexes the
    /// source; the next search is answered from the index.
    #[tokio::test]
    async fn the_worker_indexes_a_source_a_search_found_cold() {
        let mut h = harness(vec![dlna("dlna-plex", "svc-plex")]).await;
        let worker = crate::dlna_index::spawn_index_worker(
            h.ctx.clone(),
            Duration::from_secs(3600),
            Duration::ZERO,
            1_000,
            Duration::ZERO,
        );
        // The first tick of the interval fires at once and finds the
        // source due; wait for the index to appear.
        let mut warm = false;
        for _ in 0..100 {
            let v = search(&mut h, false).await;
            if stamps(&v).iter().any(|(u, _)| u == "dlna:svc-plex/bm") {
                warm = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        worker.stop().await;
        assert!(warm, "the worker must have indexed the source");
    }

    fn wall_clock_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// While the player is starting, the steward refuses a plugin's
    /// requests. A source refused in that time does not wait out the
    /// retry pause: the worker indexes it at a later look.
    #[tokio::test]
    async fn the_worker_indexes_a_source_refused_while_the_player_started() {
        let h = harness(vec![dlna("dlna-plex", "svc-plex")]).await;
        h.dispatcher.refuse_next(2);
        let worker = crate::dlna_index::spawn_index_worker(
            h.ctx.clone(),
            Duration::from_millis(20),
            Duration::ZERO,
            1_000,
            Duration::from_secs(60),
        );
        let mut indexed = false;
        for _ in 0..150 {
            if h.ctx
                .dlna_index
                .search("dlna-plex", |_| true)
                .await
                .is_some()
            {
                indexed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        worker.stop().await;
        assert!(indexed, "the source must be indexed once it browses");
        let roots = h
            .dispatcher
            .browses
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b.as_str() == "source.dlna.browse svc-plex 0")
            .count();
        assert_eq!(roots, 3, "two refused looks, then the walk");
    }

    /// With no worker running there is no start to wait for: a source
    /// that will not browse waits out the retry pause.
    #[tokio::test]
    async fn a_source_refused_outside_the_start_waits_out_the_retry_pause() {
        let h = harness(vec![dlna("dlna-plex", "svc-plex")]).await;
        h.dispatcher.refuse_next(1);
        index_all(&h).await;
        assert!(
            !h.ctx.dlna_index.due("dlna-plex", wall_clock_ms()).await,
            "not due again inside the retry pause"
        );
        assert!(h
            .ctx
            .dlna_index
            .search("dlna-plex", |_| true)
            .await
            .is_none());
    }

    /// The start is a window, and it closes: inside it a refused
    /// source stays due, after it the retry pause applies.
    #[tokio::test]
    async fn a_refused_source_stays_due_only_while_the_player_starts() {
        let h = harness(vec![dlna("dlna-plex", "svc-plex")]).await;
        h.ctx
            .dlna_index
            .begin_settling(Duration::from_millis(200))
            .await;
        h.dispatcher.refuse_next(1);
        index_all(&h).await;
        assert!(
            h.ctx.dlna_index.due("dlna-plex", wall_clock_ms()).await,
            "due at the next look while the player starts"
        );
        tokio::time::sleep(Duration::from_millis(260)).await;
        h.dispatcher.refuse_next(1);
        index_all(&h).await;
        assert!(
            !h.ctx.dlna_index.due("dlna-plex", wall_clock_ms()).await,
            "the retry pause applies once the start is over"
        );
    }

    /// An online DLNA source is searched through its browse: the
    /// matching items from the root and from a container are in
    /// the list, in the order the server listed them, stamped
    /// with the source, carrying the stable `dlna:` identity.
    #[tokio::test]
    async fn a_dlna_hit_from_an_online_source_is_in_the_list() {
        let mut h = harness(vec![dlna("dlna-1", "svc-1")]).await;
        index_all(&h).await;
        let v = search(&mut h, false).await;
        let dlna_hits: Vec<String> = stamps(&v)
            .into_iter()
            .filter(|(_, id)| id == "dlna-1")
            .map(|(uri, _)| uri)
            .collect();
        assert_eq!(dlna_hits, vec!["dlna:svc-1/i1", "dlna:svc-1/i2"], "{v}");
        // The browses were the index's, made before the search; the
        // search itself made none.
        let browses = h.dispatcher.browses.lock().unwrap().clone();
        assert_eq!(
            browses,
            vec!["source.dlna.browse svc-1 0", "source.dlna.browse svc-1 c1"],
            "root, then the container, through the browse verb"
        );
        assert!(v["stale_sources"].as_array().unwrap().is_empty());
    }

    /// A cloud source is named in `stale_sources` — not silently
    /// skipped, not filled with invented hits.
    #[tokio::test]
    async fn a_cloud_source_is_named_and_not_invented() {
        let mut h = harness(vec![cloud("cloud-1")]).await;
        let v = search(&mut h, false).await;
        assert_eq!(v["stale_sources"], json!(["cloud-1"]), "{v}");
        assert!(
            stamps(&v).iter().all(|(_, id)| id != "cloud-1"),
            "no invented cloud hits: {v}"
        );
    }

    /// A DLNA source that was asked and failed is named stale,
    /// and the rest of the list is still answered.
    #[tokio::test]
    async fn a_dlna_source_that_fails_is_named_stale() {
        let mut h =
            harness(vec![dlna("dlna-1", "svc-1"), dlna("dlna-2", "svc-fail")])
                .await;
        index_all(&h).await;
        let v = search(&mut h, false).await;
        assert_eq!(v["stale_sources"], json!(["dlna-2"]), "{v}");
        assert!(stamps(&v).iter().any(|(_, id)| id == "dlna-1"));
        assert!(stamps(&v).iter().all(|(_, id)| id != "dlna-2"));
    }

    /// A forgotten track is not a result.
    #[tokio::test]
    async fn a_forgotten_uri_is_omitted() {
        let mut h = harness(vec![]).await;
        h.ctx.forgotten.forget(LOCAL_HIT).await;
        let v = search(&mut h, false).await;
        assert!(stamps(&v).iter().all(|(uri, _)| uri != LOCAL_HIT), "{v}");
        assert_eq!(stamps(&v).len(), 2);
    }

    /// A forgotten DLNA track is not a result either: the same
    /// set, matched on the `dlna:` identity the hit carries.
    /// Searching for it does not put it back.
    #[tokio::test]
    async fn a_forgotten_dlna_uri_is_omitted() {
        let mut h = harness(vec![dlna("dlna-1", "svc-1")]).await;
        index_all(&h).await;
        h.ctx.forgotten.forget("dlna:svc-1/i1").await;
        let v = search(&mut h, false).await;
        let dlna_hits: Vec<String> = stamps(&v)
            .into_iter()
            .filter(|(_, id)| id == "dlna-1")
            .map(|(uri, _)| uri)
            .collect();
        assert_eq!(dlna_hits, vec!["dlna:svc-1/i2"], "{v}");
        assert!(
            stamps(&v).iter().all(|(uri, _)| uri != "dlna:svc-1/i1"),
            "a forgotten DLNA hit must not come back through search: {v}"
        );
    }

    /// An offline source stays out: its hits are not in the list,
    /// and it is named stale only when the caller asks to include
    /// offline sources.
    #[tokio::test]
    async fn an_offline_source_stays_out() {
        let mut h = harness(vec![]).await;
        let v = search(&mut h, false).await;
        assert!(stamps(&v).iter().all(|(uri, _)| uri != NAS_OFF_HIT), "{v}");
        assert!(v["stale_sources"].as_array().unwrap().is_empty());
        let v = search(&mut h, true).await;
        assert!(stamps(&v).iter().all(|(uri, _)| uri != NAS_OFF_HIT), "{v}");
        assert_eq!(v["stale_sources"], json!(["nas-off"]));
    }
}
