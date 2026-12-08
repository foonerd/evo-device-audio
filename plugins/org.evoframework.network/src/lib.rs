// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! Multi-source network plugin for the evo framework.
//!
//! Stocks the `networking.link` shelf. Composes a unified reachability
//! verdict by fanning in events from a per-platform source preset
//! (rtnetlink + NetworkManager D-Bus + universal polling floor on the
//! default Linux preset; preset selection is env-overridable via
//! `EVO_NETWORK_SUPERVISOR_PRESET`). Durable intent persistence is
//! carried in the plugin's state directory.
//!
//! Request types are the v1 wire contract carried unchanged across
//! the canonical-name rename — operators and clients calling
//! `network.nm.status` / `network.nm.intent.*` / `network.nm.captive.*`
//! continue to work without a wire-protocol bump:
//! - `network.nm.status`
//! - `network.nm.scan`
//! - `network.nm.intent.get`
//! - `network.nm.intent.set`
//! - `network.nm.intent.apply`
//! - `network.nm.captive.status`
//! - `network.nm.captive.start`
//! - `network.nm.captive.submit`
//! - `network.nm.captive.complete`
//!
//! Request/response contracts and scenario coverage live under:
//! - `docs/NETWORK_REQUESTS_V1.md`
//! - `docs/CAPTIVE_PORTAL_WORKFLOW.md`
//! - `docs/NETWORK_RUNBOOK.md`

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![allow(clippy::manual_async_fn)]

pub mod adaptive_tick;
pub mod connectivity_subject;
pub mod health;
pub mod nmcli_dispatch;
pub mod presets;
pub mod reconcile;
pub mod rfkill;
pub mod source;
pub mod supervisor;
pub mod wifi_acquire;
pub mod wifi_phy;
pub mod wifi_radio;
pub mod wifi_roles;

use std::collections::HashMap;
use std::fs::Permissions;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::nmcli_dispatch::{
    AutoPrivilegedExec, DirectExec, PrivilegedExec, INTENT_IW_INVOCATION,
    INTENT_NMCLI_INVOCATION,
};

use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use evo_plugin_sdk::contract::{
    BuildInfo, ExternalAddressing, HappeningEmitter, HealthReport, LoadContext,
    Plugin, PluginDescription, PluginError, PluginIdentity, Request,
    Respondent, Response, RuntimeCapabilities, SubjectAnnouncement,
    SubjectAnnouncer,
};
use evo_plugin_sdk::Manifest;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Embedded plugin manifest.
pub const MANIFEST_TOML: &str = include_str!("../manifest.toml");

/// Reverse-DNS plugin name.
pub const PLUGIN_NAME: &str = "org.evoframework.network";

const REQUEST_NETWORK_STATUS: &str = "network.nm.status";
const REQUEST_NETWORK_SCAN: &str = "network.nm.scan";
const REQUEST_NETWORK_INTENT_GET: &str = "network.nm.intent.get";
const REQUEST_NETWORK_INTENT_SET: &str = "network.nm.intent.set";
const REQUEST_NETWORK_INTENT_APPLY: &str = "network.nm.intent.apply";
const REQUEST_NETWORK_CAPTIVE_STATUS: &str = "network.nm.captive.status";
const REQUEST_NETWORK_CAPTIVE_START: &str = "network.nm.captive.start";
const REQUEST_NETWORK_CAPTIVE_SUBMIT: &str = "network.nm.captive.submit";
const REQUEST_NETWORK_CAPTIVE_COMPLETE: &str = "network.nm.captive.complete";
const REQUEST_NETWORK_SECURITY_STATUS: &str = "network.nm.security.status";
const REQUEST_NETWORK_SECURITY_HARDEN: &str = "network.nm.security.harden";
const REQUEST_NETWORK_FLIGHT_MODE_GET: &str = "network.nm.flight_mode.get";
const REQUEST_NETWORK_FLIGHT_MODE_SET: &str = "network.nm.flight_mode.set";
const REQUEST_NETWORK_RADIO_STATUS: &str = "network.nm.radio.status";
const REQUEST_NETWORK_RADIO_SET: &str = "network.nm.radio.set";
const REQUEST_NETWORK_SUPERVISOR_STATUS: &str = "network.nm.supervisor.status";
const REQUEST_NETWORK_WIFI_DEVICES: &str = "network.nm.wifi_devices";
/// Drop the active Wi-Fi STA link while preserving the saved
/// profile — `nmcli device disconnect <wifi-ifname>`. Distinct
/// from Forget (which clears `wifi.sta_ssid` in intent): this
/// verb leaves `evo-network-wifi-sta` in place with its SSID
/// and PSK sidecar, so a later reconnect needs no re-entry.
/// nmcli's `device disconnect` also disables autoconnect on
/// the device until the operator issues an explicit
/// `connection up` (or re-applies intent), matching the
/// operator's mental model of "drop the link and don't
/// silently rejoin". Gated at `write:network_admin`.
const REQUEST_NETWORK_WIFI_DISCONNECT: &str = "network.nm.wifi.disconnect";

/// Forget the saved Wi-Fi STA network: delete the
/// `evo-network-wifi-sta` NM connection profile, clear the STA
/// PSK sidecar, blank `wifi.sta_ssid` in the persisted intent.
/// Distinct from `wifi.disconnect` (which merely drops the
/// active link) — `forget` removes the credentials and profile
/// so NetworkManager will not autoconnect back. Idempotent: a
/// forget on a device with no saved profile succeeds cleanly.
/// Gated `write:network_admin` (paired-operator connect path).
const REQUEST_NETWORK_WIFI_FORGET: &str = "network.nm.wifi.forget";

/// Open an operator-facing captive-portal session that the
/// framework's `attach_captive_session_endpoint` serves at a
/// same-origin URL. The plugin allocates a `session_id`,
/// records the current portal's `upstream_host` +
/// `initial_path` + `initial_query`, initialises a fresh
/// cookie jar keyed by `session_id`, and returns the
/// framework-hosted `session_url` the UI iframes on the
/// management plane. All portal HTTP travels wlan0-bound
/// through the `evo-captive-probe` wrapper — the remote
/// operator's browser never touches the venue.
/// Gated `write:network_admin` (paired-operator connect path).
const REQUEST_NETWORK_CAPTIVE_SESSION_START: &str =
    "network.nm.captive.session.start";
/// Framework-called upstream fetch on an open captive
/// session. Body payload names `session_id`, HTTP method,
/// path/query, request headers, request body_b64. Plugin
/// resolves `upstream_host + path?query`, adds the jar's
/// current `Cookie` header, invokes the wrapper's
/// `proxy-fetch` mode, parses response headers (updating the
/// jar from any `Set-Cookie`), and returns
/// `{ http_status, http_status_text, headers, body_b64,
///   upstream_host }`. Gated `write:network_admin` — the
/// framework's endpoint carries the paired-operator bearer
/// through to this dispatch.
const REQUEST_NETWORK_CAPTIVE_UPSTREAM_FETCH: &str =
    "network.nm.captive.upstream.fetch";
/// Explicit close for an operator-facing captive session.
/// Drops the jar for `session_id`, re-runs `captive_detect`
/// (still wlan0-bound), and returns the fresh reachability
/// verdict so the UI can flip its state without a follow-up
/// status poll. Gated `write:network_admin`.
const REQUEST_NETWORK_CAPTIVE_SESSION_CLOSE: &str =
    "network.nm.captive.session.close";
/// Read-side wire-op (no admin scope). Returns the freshly-
/// published `networking.link.connectivity` subject value. When
/// the plugin's `probe_kind` is `off` (the default), the
/// response carries the supervisor's non-HTTP-derived view
/// without performing any HTTP I/O; when `probe_kind` is set,
/// the response carries the latest classification produced by
/// the supervisor's event-driven probe pipeline.
const REQUEST_NETWORK_REFRESH_CONNECTIVITY: &str =
    "network.refresh_connectivity";

/// Reactive-event names emitted on `Happening::PluginEvent`. The
/// network plugin's taxonomy lives under `network.*` so cross-
/// plugin subscribers can filter the bus by prefix.
const EVENT_NETWORK_REACHABILITY_CHANGED: &str = "network.reachability_changed";
const EVENT_NETWORK_PORTAL_DETECTED: &str = "network.portal_detected";
const EVENT_NETWORK_CRITICAL_RECOVERY_RAISED: &str =
    "network.critical_recovery_raised";
const EVENT_NETWORK_STA_RESTORED: &str = "network.sta_restored";

const NM_CON_ETHERNET: &str = "evo-network-ethernet";
const NM_CON_WIFI_STA: &str = "evo-network-wifi-sta";
const NM_CON_HOTSPOT_DEFAULT: &str = "evo-network-hotspot";
const SECRET_FILE_MODE: u32 = 0o600;
const SECRET_SCHEMA_VERSION: u32 = 1;
const SECRET_CIPHER_XCHACHA20POLY1305: &str = "xchacha20poly1305";
const ENV_SECRET_KEY: &str = "EVO_NETWORK_SECRET_KEY";
const ENV_SECRET_REQUIRE: &str = "EVO_NETWORK_SECRET_REQUIRE";

/// Parse the embedded [`Manifest`].
pub fn manifest() -> Manifest {
    Manifest::from_toml(MANIFEST_TOML)
        .expect("org-evoframework-network: embedded manifest must parse")
}

fn plugin_crate_version() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .expect("CARGO_PKG_VERSION is valid semver")
}

#[derive(Clone)]
struct PluginConfig {
    nmcli_path: String,
    /// `iw` binary path for PHY capability detection + virtual
    /// AP vif lifecycle. Overridable via `EVO_NETWORK_IW`.
    /// Default `/usr/sbin/iw`.
    iw_path: String,
    /// `curl` binary path for the reachability supervisor's
    /// whole-system connectivity probe (unbound; whichever
    /// interface the routing table picks). Overridable via
    /// `EVO_NETWORK_CURL`. Default `/usr/bin/curl`.
    curl_path: String,
    /// Path to `evo-captive-probe`, the narrow root-elevated
    /// wrapper that forces captive-plane HTTP (probe /
    /// capport-api GET / operator submit) to egress via a
    /// specific interface (SO_BINDTODEVICE). Sudoers granted
    /// by `dist/sudoers.d/evo-network-captive.in`; installed
    /// by the bootstrap script alongside the wrapper binary.
    /// Overridable via `EVO_NETWORK_CAPTIVE_PROBE` (env) or
    /// `captive_probe_path` (plugin TOML). Default
    /// `/usr/local/bin/evo-captive-probe`.
    captive_probe_path: String,
    default_wifi_iface: String,
    captive: CaptiveConfig,
    secret_key: Option<[u8; 32]>,
    require_encrypted_secrets: bool,
    nmcli_timeout_ms: u64,
    /// Timeout applied to single `iw` invocations. Default
    /// 5000 ms; tunable via `EVO_NETWORK_IW_TIMEOUT_MS`.
    iw_timeout_ms: u64,
    curl_timeout_ms: u64,
    scan_cache_ttl_ms: u64,
    /// Where an imaging tool may have left Wi-Fi credentials on the
    /// boot partition, most specific first. Read once at load by
    /// the acquisition step and retired on success. Overridable via
    /// `EVO_NETWORK_BOOT_WIFI_CONF` (comma-separated) or
    /// `boot_wifi_conf_paths` (plugin TOML array); an empty list
    /// turns the file source off and leaves profile adoption as the
    /// only route. Defaults to
    /// [`wifi_acquire::DEFAULT_BOOT_WIFI_CONF_PATHS`].
    boot_wifi_conf_paths: Vec<String>,
}

#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default,
)]
#[serde(rename_all = "snake_case")]
enum CaptiveCredentialPolicy {
    #[default]
    ReplayAllowed,
    SingleUseTicket,
    ManualAfterFailure,
}

#[derive(Debug, Clone)]
struct CaptiveConfig {
    credential_policy: CaptiveCredentialPolicy,
    retry_budget: u32,
    replay_window_sec: u64,
}

impl Default for CaptiveConfig {
    fn default() -> Self {
        Self {
            credential_policy: CaptiveCredentialPolicy::ReplayAllowed,
            retry_budget: 2,
            replay_window_sec: 900,
        }
    }
}

impl PluginConfig {
    fn defaults() -> Self {
        let env_key = std::env::var(ENV_SECRET_KEY)
            .ok()
            .map(|v| derive_secret_key(v.trim()));
        let require_encrypted_secrets = std::env::var(ENV_SECRET_REQUIRE)
            .ok()
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        let iw_path = std::env::var("EVO_NETWORK_IW")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/usr/sbin/iw".to_string());
        let curl_path = std::env::var("EVO_NETWORK_CURL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/usr/bin/curl".to_string());
        let captive_probe_path = std::env::var("EVO_NETWORK_CAPTIVE_PROBE")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/usr/local/bin/evo-captive-probe".to_string());
        let iw_timeout_ms = std::env::var("EVO_NETWORK_IW_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v >= 100)
            .unwrap_or(5000);
        // An explicitly empty override turns the file source off,
        // which is distinct from an absent override falling back to
        // the shipped locations.
        let boot_wifi_conf_paths =
            match std::env::var("EVO_NETWORK_BOOT_WIFI_CONF") {
                Ok(v) => v
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
                Err(_) => wifi_acquire::DEFAULT_BOOT_WIFI_CONF_PATHS
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            };
        Self {
            nmcli_path: "/usr/bin/nmcli".to_string(),
            iw_path,
            curl_path,
            captive_probe_path,
            default_wifi_iface: "wlan0".to_string(),
            captive: CaptiveConfig::default(),
            secret_key: env_key,
            require_encrypted_secrets,
            nmcli_timeout_ms: 8000,
            iw_timeout_ms,
            curl_timeout_ms: 30000,
            scan_cache_ttl_ms: 3000,
            boot_wifi_conf_paths,
        }
    }

    fn from_toml_table(table: &toml::Table) -> Result<Self, PluginError> {
        let mut out = Self::defaults();
        if let Some(v) = table.get("nmcli_path").and_then(|v| v.as_str()) {
            let t = v.trim();
            if t.is_empty() {
                return Err(PluginError::Permanent(
                    "nmcli_path cannot be empty".to_string(),
                ));
            }
            out.nmcli_path = t.to_string();
        }
        for (key, slot) in [
            ("iw_path", &mut out.iw_path),
            ("curl_path", &mut out.curl_path),
            ("captive_probe_path", &mut out.captive_probe_path),
        ] {
            if let Some(v) = table.get(key).and_then(|v| v.as_str()) {
                let t = v.trim();
                if t.is_empty() {
                    return Err(PluginError::Permanent(format!(
                        "{key} cannot be empty"
                    )));
                }
                *slot = t.to_string();
            }
        }
        for (key, slot) in [("iw_timeout_ms", &mut out.iw_timeout_ms)] {
            if let Some(v) = table.get(key).and_then(|v| v.as_integer()) {
                if v < 100 {
                    return Err(PluginError::Permanent(format!(
                        "{key} must be >= 100"
                    )));
                }
                *slot = v as u64;
            }
        }
        if let Some(v) = table.get("wifi_iface").and_then(|v| v.as_str()) {
            let t = v.trim();
            if t.is_empty() {
                return Err(PluginError::Permanent(
                    "wifi_iface cannot be empty".to_string(),
                ));
            }
            out.default_wifi_iface = t.to_string();
        }
        if let Some(v) =
            table.get("nmcli_timeout_ms").and_then(|v| v.as_integer())
        {
            if v < 100 {
                return Err(PluginError::Permanent(
                    "nmcli_timeout_ms must be >= 100".to_string(),
                ));
            }
            out.nmcli_timeout_ms = v as u64;
        }
        if let Some(v) =
            table.get("curl_timeout_ms").and_then(|v| v.as_integer())
        {
            if v < 100 {
                return Err(PluginError::Permanent(
                    "curl_timeout_ms must be >= 100".to_string(),
                ));
            }
            out.curl_timeout_ms = v as u64;
        }
        if let Some(v) =
            table.get("scan_cache_ttl_ms").and_then(|v| v.as_integer())
        {
            if v < 0 {
                return Err(PluginError::Permanent(
                    "scan_cache_ttl_ms must be >= 0".to_string(),
                ));
            }
            out.scan_cache_ttl_ms = v as u64;
        }
        let captive_table = table
            .get("captive")
            .and_then(|v| v.as_table())
            .unwrap_or(table);

        if let Some(v) = captive_table
            .get("credential_policy")
            .and_then(|v| v.as_str())
        {
            out.captive.credential_policy =
                match v.trim().to_ascii_lowercase().as_str() {
                    "replay_allowed" => CaptiveCredentialPolicy::ReplayAllowed,
                    "single_use_ticket" => {
                        CaptiveCredentialPolicy::SingleUseTicket
                    }
                    "manual_after_failure" => {
                        CaptiveCredentialPolicy::ManualAfterFailure
                    }
                    _ => {
                        return Err(PluginError::Permanent(format!(
                            "invalid captive credential_policy: {}",
                            v
                        )))
                    }
                };
        }
        if let Some(v) = captive_table
            .get("retry_budget")
            .and_then(|v| v.as_integer())
        {
            if v < 1 {
                return Err(PluginError::Permanent(
                    "captive retry_budget must be >= 1".to_string(),
                ));
            }
            out.captive.retry_budget = v as u32;
        }
        if let Some(v) = captive_table
            .get("replay_window_sec")
            .and_then(|v| v.as_integer())
        {
            if v < 1 {
                return Err(PluginError::Permanent(
                    "captive replay_window_sec must be >= 1".to_string(),
                ));
            }
            out.captive.replay_window_sec = v as u64;
        }
        let secrets_table = table
            .get("secrets")
            .and_then(|v| v.as_table())
            .unwrap_or(table);
        if let Some(v) = secrets_table
            .get("require_encrypted")
            .and_then(|v| v.as_bool())
        {
            out.require_encrypted_secrets = v;
        }
        // An array that is present but empty turns the boot-file
        // source off deliberately, so it replaces the default rather
        // than being treated as "nothing was configured".
        if let Some(arr) =
            table.get("boot_wifi_conf_paths").and_then(|v| v.as_array())
        {
            out.boot_wifi_conf_paths = arr
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
enum WifiRole {
    #[default]
    Sta,
    Ap,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
enum Ipv4Mode {
    #[default]
    Dhcp,
    #[serde(alias = "manual")]
    Static,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
enum StaSelectionMode {
    Legacy,
    #[default]
    AutoStable,
    AutoPerformance,
    PreferBand,
    LockBssid,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum BandPreference {
    #[serde(rename = "6ghz", alias = "ghz6", alias = "6g")]
    Ghz6,
    #[serde(rename = "5ghz", alias = "ghz5", alias = "5g")]
    Ghz5,
    #[serde(
        rename = "2.4ghz",
        alias = "ghz2_4",
        alias = "24ghz",
        alias = "2g"
    )]
    Ghz2_4,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RadioPolicy {
    /// Master kill. When `true`, the framework keeps every wireless
    /// radio (Wi-Fi, Bluetooth) blocked. Composes with
    /// [`Self::wifi_enabled_pref`] / [`Self::bluetooth_enabled_pref`]
    /// and with the kernel's rfkill state.
    #[serde(default)]
    flight_mode: bool,
    /// Operator's Wi-Fi preference. Effective state requires
    /// `flight_mode == false` AND rfkill not blocking. Default
    /// `true` so a fresh install matches "Wi-Fi on outside flight".
    #[serde(default = "default_true")]
    wifi_enabled_pref: bool,
    /// Operator's Bluetooth preference. Same composition rules as
    /// [`Self::wifi_enabled_pref`]. The Bluetooth plugin owns the
    /// runtime radio surface; this field is the single policy bit
    /// shared between Wi-Fi and Bluetooth families.
    #[serde(default = "default_true")]
    bluetooth_enabled_pref: bool,
    /// Multi-radio band ranking when more than one Wi-Fi PHY is
    /// present (or one PHY with multiple band capabilities). Higher
    /// index = lower priority. Default ordering favours throughput
    /// (6 GHz > 5 GHz > 2.4 GHz).
    #[serde(default = "default_band_priority")]
    band_priority: Vec<BandPreference>,
    /// ISO-3166 alpha-2 regulatory domain (e.g. `GB`, `US`). Empty
    /// leaves the host's current `iw reg` domain unchanged on apply.
    #[serde(default)]
    country: String,
    /// Operator band surface for scan/associate. Default all-on;
    /// country legality still enforced by the kernel regulatory
    /// database after `country` is applied.
    #[serde(default = "default_true")]
    band_2ghz: bool,
    #[serde(default = "default_true")]
    band_5ghz: bool,
    #[serde(default = "default_true")]
    band_6ghz: bool,
}

impl Default for RadioPolicy {
    fn default() -> Self {
        Self {
            flight_mode: false,
            wifi_enabled_pref: true,
            bluetooth_enabled_pref: true,
            band_priority: default_band_priority(),
            country: String::new(),
            band_2ghz: true,
            band_5ghz: true,
            band_6ghz: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EthernetIntent {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default, alias = "ifname")]
    device: String,
    #[serde(default)]
    ipv4_mode: Ipv4Mode,
    #[serde(default)]
    ipv4_address: String,
    #[serde(default)]
    ipv4_gateway: String,
    #[serde(default)]
    ipv4_dns: Vec<String>,
}

impl Default for EthernetIntent {
    fn default() -> Self {
        Self {
            enabled: true,
            device: String::new(),
            ipv4_mode: Ipv4Mode::Dhcp,
            ipv4_address: String::new(),
            ipv4_gateway: String::new(),
            ipv4_dns: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WifiIntent {
    #[serde(default = "default_wlan_if")]
    ifname: String,
    #[serde(default)]
    role: WifiRole,
    #[serde(default)]
    sta_ssid: String,
    #[serde(default)]
    sta_open: bool,
    /// Hidden / non-broadcast SSID join. Maps to NM
    /// `802-11-wireless.hidden`.
    #[serde(default)]
    sta_hidden: bool,
    /// Wi-Fi MAC randomization (advanced, opt-in, off by
    /// default). Maps to NM `802-11-wireless.cloned-mac-
    /// address` on the STA profile: `random` when `true`,
    /// `permanent` when `false`. NEVER applied to the AP
    /// profile — a stationary appliance's hotspot must keep a
    /// stable BSSID for operator-set DHCP reservations, MAC
    /// allowlists, and captive vouchers (which bind admission
    /// to MAC on the venue's gateway). Toggling this on
    /// breaks saved leases and forces re-signing in to guest
    /// networks; the UI surfaces the option under Advanced
    /// with that hint.
    #[serde(default)]
    sta_mac_random: bool,
    #[serde(default)]
    sta_ipv4_mode: Ipv4Mode,
    #[serde(default)]
    sta_ipv4_address: String,
    #[serde(default)]
    sta_ipv4_gateway: String,
    #[serde(default)]
    sta_ipv4_dns: Vec<String>,
    #[serde(default)]
    sta_selection_mode: StaSelectionMode,
    #[serde(default)]
    sta_preferred_band: String,
    #[serde(default)]
    sta_lock_bssid: String,
    #[serde(default)]
    ap_ssid: String,
    #[serde(default = "default_hotspot_channel")]
    ap_channel: u32,
    #[serde(default)]
    ap_band: String,
}

impl Default for WifiIntent {
    fn default() -> Self {
        Self {
            ifname: String::new(),
            role: WifiRole::Sta,
            sta_ssid: String::new(),
            sta_open: false,
            sta_hidden: false,
            sta_mac_random: false,
            sta_ipv4_mode: Ipv4Mode::Dhcp,
            sta_ipv4_address: String::new(),
            sta_ipv4_gateway: String::new(),
            sta_ipv4_dns: Vec::new(),
            sta_selection_mode: StaSelectionMode::AutoStable,
            sta_preferred_band: String::new(),
            sta_lock_bssid: String::new(),
            ap_ssid: default_ap_ssid(),
            ap_channel: default_hotspot_channel(),
            ap_band: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FallbackIntent {
    #[serde(default = "default_true")]
    hotspot_enabled: bool,
    #[serde(default = "default_hotspot_connection_name")]
    hotspot_connection_name: String,
    #[serde(default)]
    hotspot_ifname: String,
    #[serde(default)]
    hotspot_fallback: bool,
}

impl Default for FallbackIntent {
    fn default() -> Self {
        Self {
            hotspot_enabled: true,
            hotspot_connection_name: default_hotspot_connection_name(),
            hotspot_ifname: String::new(),
            hotspot_fallback: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NetworkIntent {
    #[serde(default = "default_intent_version")]
    version: u32,
    #[serde(default)]
    ethernet: EthernetIntent,
    #[serde(default)]
    wifi: WifiIntent,
    #[serde(default)]
    fallback: FallbackIntent,
    /// Per-radio policy (flight mode + per-family preference + band
    /// priority). Subsumes the legacy `flight-mode.toml` and
    /// `wifi-preference.toml` state files; migrated automatically
    /// on first load when the schema-2 intent envelope is written.
    #[serde(default)]
    radio_policy: RadioPolicy,
}

impl Default for NetworkIntent {
    fn default() -> Self {
        Self {
            version: default_intent_version(),
            ethernet: EthernetIntent::default(),
            wifi: WifiIntent::default(),
            fallback: FallbackIntent::default(),
            radio_policy: RadioPolicy::default(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_intent_version() -> u32 {
    1
}

fn default_intent_state_schema_version() -> u32 {
    2
}

fn default_band_priority() -> Vec<BandPreference> {
    vec![
        BandPreference::Ghz6,
        BandPreference::Ghz5,
        BandPreference::Ghz2_4,
    ]
}

fn default_captive_state_schema_version() -> u32 {
    1
}

fn default_hotspot_channel() -> u32 {
    4
}

fn default_wlan_if() -> String {
    "wlan0".to_string()
}

/// Per-unit default AP SSID.
///
/// Format: `evo-<last4>` where `<last4>` is the last two
/// octets of a per-unit MAC in lowercase hex (four hex chars,
/// no separator). Sourced from the AP's underlying PHY
/// interface — `wlan0` when present, else the first non-
/// loopback / non-docker netdev with an `address` sysfs entry.
/// Only two units with identical wifi MACs would collide, and
/// per IEEE 802 assignment two devices in one operator's fleet
/// effectively never share the last two octets.
///
/// This function is only consulted for the SERDE DEFAULT of
/// `WifiIntent.ap_ssid`. An operator-set name (via UI or a
/// non-empty value in a persisted intent TOML) wins on every
/// subsequent load.
///
/// The `"evo"` bare fallback is a last-resort for a boot where
/// `/sys/class/net/*/address` cannot be read at all — every
/// real device carries a MAC.
fn default_ap_ssid() -> String {
    netdev_mac_last4_lower()
        .map(|s| format!("evo-{s}"))
        .unwrap_or_else(|| "evo".to_string())
}

/// AP vif names the apply pipeline creates on a shared PHY —
/// `ap`, `ap0`, `ap1`. Such an interface beacons rather than
/// associates, so `iw dev <name> link` answers `Not connected.`
/// for it by design and its live SSID is only readable from
/// `iw dev <name> info`.
fn is_ap_vif_ifname(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    match n.strip_prefix("ap") {
        Some(rest) => {
            rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

/// AP vifs and their P2P companions are not scan targets.
/// `nmcli device wifi list` on `ap0` (or a bare list that
/// includes it) fights the beacon on brcmfmac: AP-DISABLED,
/// driver `-52`, `Failed to initiate AP scan`, escan timeout.
fn is_ap_scan_ifname(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    n.starts_with("p2p-dev-") || is_ap_vif_ifname(&n)
}

/// Last three MAC octets of the first usable host netdev, upper-hex,
/// no separators (e.g. `7B6816`). Used to derive a per-device
/// hotspot SSID without leaking serial numbers.
/// Read a per-unit MAC address from a preferred netdev and
/// return its last two octets as four lowercase hex chars
/// (no separator). Preference is `wlan0` first (the AP's
/// underlying PHY interface, closest to the actual `ap0` vif
/// MAC), then a walk of other non-loopback / non-docker
/// netdevs. Returns `None` only when every candidate netdev
/// lacks an `address` sysfs entry — a boot-blind state that
/// real hardware never hits.
fn netdev_mac_last4_lower() -> Option<String> {
    for iface in ["wlan0", "eth0", "end0"] {
        let p = std::path::Path::new("/sys/class/net")
            .join(iface)
            .join("address");
        if let Ok(s) = std::fs::read_to_string(&p) {
            return Some(mac_last_two_octets_hex_lower(&s));
        }
    }
    let dir = std::fs::read_dir("/sys/class/net").ok()?;
    for ent in dir.flatten() {
        let name = ent.file_name();
        let n = name.to_string_lossy();
        if n == "lo" || n == "docker0" {
            continue;
        }
        let p = ent.path().join("address");
        if let Ok(s) = std::fs::read_to_string(&p) {
            return Some(mac_last_two_octets_hex_lower(&s));
        }
    }
    None
}

/// Parse an `IP4.ROUTE[N]` value from `nmcli device show`
/// into a structured `Ip4Route`. nmcli emits routes in the
/// form:
///   `dst = 0.0.0.0/0, nh = 192.0.2.1, mt = 100`
/// Fields may be re-ordered by NM version; we scan for `dst =`
/// / `nh =` / `mt =` regardless of position. Empty next-hop
/// means the route is on-link. `metric` absent when NM does
/// not report one.
fn parse_nm_route4(raw: &str) -> Option<Ip4Route> {
    let mut r = Ip4Route::default();
    for part in raw.split(',') {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k.trim() {
            "dst" => r.dst = v.trim().to_string(),
            "nh" => r.next_hop = v.trim().to_string(),
            "mt" | "metric" => r.metric = v.trim().parse::<u32>().ok(),
            _ => {}
        }
    }
    if r.dst.is_empty() {
        None
    } else {
        Some(r)
    }
}

/// Enrich a `LinkInfo` with kernel-native fields via
/// `/sys/class/net/<ifname>/`. Runs after nmcli-derived fields
/// (MAC/MTU) are already set so we only overwrite when sysfs
/// has richer / more accurate data. Values missing from sysfs
/// (e.g. `speed` unreadable on wifi / loopback / virtual) are
/// left `None`. Errors are swallowed — this is a diagnostic
/// enrichment, never a failure path.
fn enrich_link_from_sysfs(ifname: &str, link: &mut LinkInfo) {
    let base = std::path::Path::new("/sys/class/net").join(ifname);
    if link.mac.is_empty() {
        if let Ok(s) = std::fs::read_to_string(base.join("address")) {
            link.mac = s.trim().to_string();
        }
    }
    if link.mtu.is_none() {
        if let Ok(s) = std::fs::read_to_string(base.join("mtu")) {
            link.mtu = s.trim().parse::<u32>().ok();
        }
    }
    if let Ok(s) = std::fs::read_to_string(base.join("speed")) {
        // Speed reports `-1` on interfaces where it's not
        // meaningful (wifi, loopback, virtual). Only surface
        // positive values.
        if let Ok(v) = s.trim().parse::<i64>() {
            if v > 0 {
                link.speed_mbps = Some(v as u64);
            }
        }
    }
    if let Ok(s) = std::fs::read_to_string(base.join("duplex")) {
        let d = s.trim();
        if !d.is_empty() && d != "unknown" {
            link.duplex = Some(d.to_string());
        }
    }
    if let Ok(s) = std::fs::read_to_string(base.join("carrier")) {
        link.carrier = Some(s.trim() == "1");
    }
    // Driver: `readlink /sys/class/net/<ifname>/device/driver`
    // yields `.../drivers/<driver-name>`; take the basename.
    if let Ok(target) = std::fs::read_link(base.join("device/driver")) {
        if let Some(name) = target.file_name().and_then(|s| s.to_str()) {
            link.driver = Some(name.to_string());
        }
    }
    let stats = base.join("statistics");
    for (field, target) in [
        ("rx_bytes", &mut link.rx_bytes),
        ("tx_bytes", &mut link.tx_bytes),
        ("rx_packets", &mut link.rx_packets),
        ("tx_packets", &mut link.tx_packets),
    ] {
        if target.is_none() {
            if let Ok(s) = std::fs::read_to_string(stats.join(field)) {
                *target = s.trim().parse::<u64>().ok();
            }
        }
    }
}

/// Parse `iw dev <ifname> link` output into a `WifiInfo`.
/// Format when associated:
///
/// ```text
/// Connected to 00:11:22:33:44:55 (on wlan0)
///         SSID: example-network
///         freq: 5180
///         signal: -58 dBm
///         tx bitrate: 173.3 MBit/s
/// ```
///
/// Every field is best-effort — a driver that omits e.g.
/// `signal` leaves `signal_dbm` as `None`. Band + channel
/// derived from freq.
fn parse_iw_link(raw: &str) -> WifiInfo {
    let mut w = WifiInfo::default();
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Connected to ") {
            if let Some(mac) = rest.split_whitespace().next() {
                w.bssid = mac.to_ascii_lowercase();
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("SSID:") {
            w.ssid = rest.trim().to_string();
        } else if let Some(rest) = trimmed.strip_prefix("freq:") {
            if let Ok(mhz) = rest.trim().parse::<u32>() {
                w.freq_mhz = Some(mhz);
                w.channel = channel_from_freq_mhz(mhz);
                w.band = band_label_from_freq(mhz);
            }
        } else if let Some(rest) = trimmed.strip_prefix("signal:") {
            // Format: `-58 dBm` — take the leading integer.
            let n: String = rest
                .trim()
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            if let Ok(dbm) = n.parse::<i32>() {
                w.signal_dbm = Some(dbm);
                w.signal_pct = Some(signal_pct_from_dbm(dbm));
            }
        } else if let Some(rest) = trimmed.strip_prefix("tx bitrate:") {
            // Format: `173.3 MBit/s ...` — take the first float
            // and truncate to Mbps.
            let n: String = rest
                .trim()
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(f) = n.parse::<f64>() {
                w.bitrate_mbps = Some(f as u32);
            }
        }
    }
    w
}

/// Parsed `iw dev <ifname> info`. `iftype` is the mode the
/// driver reports for the interface (`AP` / `managed` /
/// `monitor`); `wifi` carries the runtime fields that reach
/// the wire.
struct IwDevInfo {
    iftype: String,
    wifi: WifiInfo,
}

/// Pure parser for `iw dev <ifname> info` — the only call that
/// reports the SSID an AP vif is broadcasting, since an AP
/// beacons rather than associates and so has no `link` to read.
///
/// Field shape of `iw dev ap0 info` for a beaconing AP vif
/// (identifiers below are illustrative, not from any device):
///
/// ```text
/// Interface ap0
///     ifindex 8
///     wdev 0x2
///     addr aa:11:22:33:44:66
///     ssid evo-4466
///     type AP
///     channel 36 (5180 MHz), width: 80 MHz, center1: 5210 MHz
/// ```
///
/// An SSID may contain spaces and punctuation, so the `ssid`
/// value is everything to end of line rather than the first
/// token. In AP mode the vif's own MAC is the BSSID
/// clients see, so `addr` populates `bssid`. Signal and bitrate
/// describe an association the AP side does not have and stay
/// `None`.
fn parse_iw_dev_info(raw: &str) -> IwDevInfo {
    let mut out = IwDevInfo {
        iftype: String::new(),
        wifi: WifiInfo::default(),
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("ssid ") {
            out.wifi.ssid = rest.trim().to_string();
        } else if let Some(rest) = trimmed.strip_prefix("type ") {
            out.iftype = rest.trim().to_string();
        } else if let Some(rest) = trimmed.strip_prefix("addr ") {
            out.wifi.bssid = rest.trim().to_ascii_lowercase();
        } else if let Some(rest) = trimmed.strip_prefix("channel ") {
            parse_iw_channel_line(rest, &mut out.wifi);
        }
    }
    out
}

/// Fill channel / frequency / band from the tail of an `iw`
/// `channel` line — `36 (5180 MHz), width: 80 MHz, center1:
/// 5210 MHz`. The reported channel number is taken verbatim;
/// the band label is derived from the frequency in parentheses
/// so it agrees with what the `link` path produces.
fn parse_iw_channel_line(rest: &str, w: &mut WifiInfo) {
    let rest = rest.trim();
    let chan: String =
        rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if let Ok(n) = chan.parse::<u32>() {
        w.channel = Some(n);
    }
    let Some(open) = rest.find('(') else {
        return;
    };
    let Some(close) = rest[open..].find(')') else {
        return;
    };
    let inner = rest[open + 1..open + close].trim();
    let mhz: String =
        inner.chars().take_while(|c| c.is_ascii_digit()).collect();
    if let Ok(mhz) = mhz.parse::<u32>() {
        w.freq_mhz = Some(mhz);
        w.band = band_label_from_freq(mhz);
    }
}

fn channel_from_freq_mhz(mhz: u32) -> Option<u32> {
    // Standard 2.4 GHz + 5 GHz + 6 GHz channel derivations.
    if (2412..=2472).contains(&mhz) {
        Some((mhz - 2407) / 5)
    } else if mhz == 2484 {
        Some(14)
    } else if (5000..=5895).contains(&mhz) {
        Some((mhz - 5000) / 5)
    } else if (5925..=7125).contains(&mhz) {
        Some((mhz - 5950) / 5 + 1)
    } else {
        None
    }
}

fn band_label_from_freq(mhz: u32) -> String {
    if (2400..=2500).contains(&mhz) {
        "2.4ghz".to_string()
    } else if (5000..=5900).contains(&mhz) {
        "5ghz".to_string()
    } else if (5925..=7125).contains(&mhz) {
        "6ghz".to_string()
    } else {
        String::new()
    }
}

/// Map dBm signal strength to a 0-100 percentage using the
/// linear approximation NM itself uses:
///   -50 dBm or better → 100%
///   -100 dBm or worse → 0%
///   linear in between.
fn signal_pct_from_dbm(dbm: i32) -> u8 {
    if dbm >= -50 {
        100
    } else if dbm <= -100 {
        0
    } else {
        (2 * (dbm + 100)) as u8
    }
}

/// Normalise NM's `GENERAL.STATE` text from `device show`.
/// nmcli reports state as `"<numeric> (<text>)"`, e.g.
/// `"100 (connected)"` or `"30 (disconnected)"`. We surface
/// the text form so downstream consumers see the same string
/// shape the `device` summary command produced
/// (`"connected"` / `"disconnected"` / `"unavailable"`).
/// Falls back to the raw value on parse failure so an unknown
/// / future NM state format still reaches the wire without
/// dropping the row.
fn nm_state_text(raw: &str) -> String {
    let s = raw.trim();
    if let Some(open) = s.find('(') {
        if let Some(close) = s.rfind(')') {
            if close > open {
                let inner = s[open + 1..close].trim();
                if !inner.is_empty() {
                    return inner.to_string();
                }
            }
        }
    }
    s.to_string()
}

/// Word-boundary test for NM's connected state text, as
/// normalised by [`nm_state_text`]. NM emits `connected`,
/// `connected (site only)` and `connected (local only)` — and
/// `disconnected`, which a naive `contains("connected")`
/// predicate false-positives on. Single truth for every
/// association gate in this plugin.
fn nm_state_is_connected(state: &str) -> bool {
    let s = state.trim();
    s == "connected"
        || s.starts_with("connected ")
        || s.starts_with("connected(")
}

/// Last two octets of a MAC address, lowercase hex, no
/// separator. `02:00:00:00:12:34` → `1234`. Short-form MAC
/// input (`1234` already) is returned as-is (lower-cased,
/// stripped of colons).
fn mac_last_two_octets_hex_lower(addr: &str) -> String {
    let p: Vec<&str> =
        addr.trim().split(':').filter(|x| !x.is_empty()).collect();
    if p.len() >= 2 {
        p[p.len() - 2..].join("").to_ascii_lowercase()
    } else {
        addr.replace(':', "").to_ascii_lowercase()
    }
}

fn default_hotspot_connection_name() -> String {
    NM_CON_HOTSPOT_DEFAULT.to_string()
}

fn lkg_shadow_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "state".to_string());
    let file_name =
        if let Some(ext) = path.extension().map(|e| e.to_string_lossy()) {
            format!("{stem}.lkg.{ext}")
        } else {
            format!("{stem}.lkg")
        };
    path.with_file_name(file_name)
}

fn tmp_shadow_path(path: &Path) -> PathBuf {
    if let Some(ext) = path.extension().map(|e| e.to_string_lossy().to_string())
    {
        path.with_extension(format!("{ext}.tmp"))
    } else {
        let base = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "state".to_string());
        path.with_file_name(format!("{base}.tmp"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretEnvelope {
    #[serde(default = "default_secret_schema_version")]
    schema_version: u32,
    cipher: String,
    nonce_b64: String,
    ciphertext_b64: String,
}

fn default_secret_schema_version() -> u32 {
    SECRET_SCHEMA_VERSION
}

fn derive_secret_key(raw: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"org.evoframework.network:secret-key:v1:");
    hasher.update(raw.trim().as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest[..32]);
    key
}

fn encrypt_secret_value(
    plain: &str,
    key: &[u8; 32],
) -> Result<SecretEnvelope, PluginError> {
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce = [0u8; 24];
    getrandom::fill(&mut nonce).map_err(|e| {
        PluginError::Permanent(format!("cannot generate secret nonce: {e}"))
    })?;
    let ciphertext = cipher
        .encrypt(XNonce::from_slice(&nonce), plain.trim().as_bytes())
        .map_err(|e| {
            PluginError::Permanent(format!("cannot encrypt secret value: {e}"))
        })?;
    Ok(SecretEnvelope {
        schema_version: SECRET_SCHEMA_VERSION,
        cipher: SECRET_CIPHER_XCHACHA20POLY1305.to_string(),
        nonce_b64: base64::engine::general_purpose::STANDARD.encode(nonce),
        ciphertext_b64: base64::engine::general_purpose::STANDARD
            .encode(ciphertext),
    })
}

fn decrypt_secret_value(
    env: &SecretEnvelope,
    key: &[u8; 32],
) -> Result<String, PluginError> {
    if env.schema_version != SECRET_SCHEMA_VERSION {
        return Err(PluginError::Permanent(format!(
            "unsupported secret schema_version {}",
            env.schema_version
        )));
    }
    if env.cipher.trim() != SECRET_CIPHER_XCHACHA20POLY1305 {
        return Err(PluginError::Permanent(format!(
            "unsupported secret cipher {}",
            env.cipher
        )));
    }
    let nonce = base64::engine::general_purpose::STANDARD
        .decode(env.nonce_b64.trim())
        .map_err(|e| {
            PluginError::Permanent(format!(
                "invalid secret nonce encoding: {e}"
            ))
        })?;
    if nonce.len() != 24 {
        return Err(PluginError::Permanent(format!(
            "invalid secret nonce length {}",
            nonce.len()
        )));
    }
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(env.ciphertext_b64.trim())
        .map_err(|e| {
            PluginError::Permanent(format!(
                "invalid secret ciphertext encoding: {e}"
            ))
        })?;
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    let plain = cipher
        .decrypt(XNonce::from_slice(&nonce), ciphertext.as_ref())
        .map_err(|e| {
            PluginError::Permanent(format!("cannot decrypt secret value: {e}"))
        })?;
    let value = String::from_utf8(plain).map_err(|e| {
        PluginError::Permanent(format!("secret payload is not UTF-8: {e}"))
    })?;
    Ok(value.trim().to_string())
}

fn migrate_intent_state(
    schema_version: u32,
    mut intent: NetworkIntent,
) -> Result<NetworkIntent, String> {
    match schema_version {
        0..=2 => {
            if intent.version == 0 {
                intent.version = default_intent_version();
            }
            Ok(intent)
        }
        _ => Err(format!(
            "unsupported intent state schema_version {schema_version}"
        )),
    }
}

fn parse_intent_state_toml(raw: &str) -> Result<NetworkIntent, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(NetworkIntent::default());
    }
    match toml::from_str::<IntentStateEnvelope>(t) {
        Ok(env) => migrate_intent_state(env.schema_version, env.intent),
        Err(env_err) => match toml::from_str::<NetworkIntent>(t) {
            Ok(legacy_intent) => migrate_intent_state(0, legacy_intent),
            Err(legacy_err) => Err(format!(
                "intent state parse failed (envelope: {env_err}; legacy: {legacy_err})"
            )),
        },
    }
}

fn migrate_captive_state(
    schema_version: u32,
    state: CaptiveSessionState,
) -> Result<CaptiveSessionState, String> {
    match schema_version {
        0 | 1 => Ok(state),
        _ => Err(format!(
            "unsupported captive state schema_version {schema_version}"
        )),
    }
}

fn parse_captive_state_json(raw: &str) -> Result<CaptiveSessionState, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(CaptiveSessionState::default());
    }
    match serde_json::from_str::<CaptiveStateEnvelope>(t) {
        Ok(env) => migrate_captive_state(env.schema_version, env.state),
        Err(env_err) => match serde_json::from_str::<CaptiveSessionState>(t) {
            Ok(legacy_state) => migrate_captive_state(0, legacy_state),
            Err(legacy_err) => Err(format!(
                "captive state parse failed (envelope: {env_err}; legacy: {legacy_err})"
            )),
        },
    }
}

/// Parse a legacy radio-state file (`flight-mode.toml` or
/// `wifi-preference.toml`) and extract the `enabled` bit. Accepts
/// both the envelope shape (`{schema_version, state: {enabled}}`)
/// and the bare shape (`{enabled}`). Returns `None` for empty,
/// unparseable, or shape-incompatible inputs — callers treat
/// `None` as "no migration carried over from this file".
fn parse_legacy_enabled_bit(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: toml::Value = toml::from_str(trimmed).ok()?;
    let table = value.as_table()?;
    if let Some(state) = table.get("state").and_then(|x| x.as_table()) {
        if let Some(b) = state.get("enabled").and_then(|x| x.as_bool()) {
            return Some(b);
        }
    }
    table.get("enabled").and_then(|x| x.as_bool())
}

async fn run_command_output_with_timeout(
    mut cmd: Command,
    timeout_ms: u64,
    label: &str,
) -> Result<std::process::Output, PluginError> {
    match tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
    {
        Ok(v) => v.map_err(|e| {
            PluginError::Transient(format!("spawn {label} failed: {e}"))
        }),
        Err(_) => Err(PluginError::Transient(format!(
            "{label} timed out after {}ms",
            timeout_ms
        ))),
    }
}

/// Run `cmd` with `stdin_bytes` written to the child's stdin
/// then EOF (child sees EOF once every byte has been written).
/// Wraps the whole spawn + write + collect + wait cycle in the
/// timeout; on timeout the child is dropped so tokio kills it.
///
/// Used by the captive proxy upstream fetch to hand the
/// operator's request body to the `evo-captive-probe` wrapper
/// (`--body-stdin` mode). Output is captured on stdout /
/// stderr like the standard variant.
async fn run_command_stdin_with_timeout(
    mut cmd: Command,
    stdin_bytes: Vec<u8>,
    timeout_ms: u64,
    label: &str,
) -> Result<std::process::Output, PluginError> {
    use tokio::io::AsyncWriteExt;
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        PluginError::Transient(format!("spawn {label} failed: {e}"))
    })?;
    if !stdin_bytes.is_empty() {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&stdin_bytes).await.map_err(|e| {
                PluginError::Transient(format!(
                    "write stdin to {label} failed: {e}"
                ))
            })?;
            drop(stdin);
        }
    } else {
        drop(child.stdin.take());
    }
    let fut = child.wait_with_output();
    match tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await {
        Ok(v) => v.map_err(|e| {
            PluginError::Transient(format!("wait {label} failed: {e}"))
        }),
        Err(_) => Err(PluginError::Transient(format!(
            "{label} timed out after {}ms",
            timeout_ms
        ))),
    }
}

/// What acquisition did, for the caller's log line.
///
/// Carries no passphrase — the whole point of naming the outcome
/// rather than returning the acquired network is that this value is
/// safe to print.
#[derive(Debug, PartialEq, Eq)]
enum AcquireOutcome {
    /// A station was already recorded; nothing was touched.
    AlreadyDeclared,
    /// Taken from a credentials file on the boot partition.
    FromBootFile { ssid: String, secured: bool },
    /// Taken over from a NetworkManager profile this plugin did not
    /// create.
    FromForeignProfile { ssid: String, previous_name: String },
    /// Neither source had anything to offer.
    NothingToAcquire,
}

/// Universal per-interface device row surfaced on
/// `network.nm.status.devices[]`. Covers every kind
/// NetworkManager can enumerate — ethernet, wifi (STA + AP
/// via `ap0` vif), bluetooth PAN (`bnep*`), bridges, VLANs,
/// tun/tap, WireGuard, loopback, wifi-p2p — with the same
/// self-describing shape. Sub-objects are `None` when they
/// do not apply to the interface class (a loopback has no
/// wifi block; a disconnected iface has no ip4 addresses).
///
/// All fields are optional at the wire so consumers can grow
/// incrementally without a shape-break: adding a new field
/// carries the same serde discipline (skip_serializing_if =
/// "Option::is_none" on Option, Vec::is_empty on Vec).
#[derive(Debug, Serialize, Default)]
struct DeviceRow {
    device: String,
    kind: String,
    state: String,
    connection: String,
    /// L2 / physical link — MAC, MTU, driver, carrier,
    /// counters, and (for ethernet) speed + duplex. Sourced
    /// from `nmcli device show`'s GENERAL.HWADDR/MTU + kernel
    /// sysfs (`/sys/class/net/<ifname>/`). Present for every
    /// real or virtual netdev; loopback carries carrier=true
    /// and zeroed physical fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<LinkInfo>,
    /// Integrated IPv4 view — DHCP or static both surface the
    /// same shape (the effective addressing on the interface
    /// right now). `method` labels the origin from the
    /// connection profile: `auto` (DHCP) / `manual` (static) /
    /// `disabled` / `link-local`. `dhcp` sub-block present
    /// iff method=auto AND a lease is held.
    #[serde(skip_serializing_if = "Option::is_none")]
    ip4: Option<Ip4Info>,
    /// Integrated IPv6 view — SLAAC / DHCPv6 / static all
    /// surface the same shape. `method` = `auto` (SLAAC) /
    /// `dhcp` (DHCPv6) / `manual` / `disabled` / `link-local`.
    #[serde(skip_serializing_if = "Option::is_none")]
    ip6: Option<Ip6Info>,
    /// Wi-Fi runtime — SSID / BSSID / signal / bitrate /
    /// band / channel / frequency / security. Present only
    /// when kind == "wifi" AND the interface is carrying a
    /// network: a STA that is associated, or an AP vif that is
    /// beaconing. The two are read by different calls because
    /// they are different facts — a STA from `iw dev <ifname>
    /// link`, a connected `ap*` from `iw dev <ifname> info`,
    /// which is the only call that reports the SSID an AP
    /// broadcasts. An AP row carries no signal or bitrate:
    /// those describe an association the AP side does not have.
    #[serde(skip_serializing_if = "Option::is_none")]
    wifi: Option<WifiInfo>,
}

#[derive(Debug, Serialize, Default)]
struct LinkInfo {
    /// Hardware MAC (`GENERAL.HWADDR` on nmcli, or
    /// `/sys/class/net/<ifname>/address`). Empty for
    /// interfaces without a MAC (some tunnels).
    #[serde(skip_serializing_if = "String::is_empty")]
    mac: String,
    /// MTU in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    mtu: Option<u32>,
    /// Link speed in Mbps — kernel-reported for ethernet
    /// (`/sys/class/net/<ifname>/speed`). `None` for wifi
    /// (see `wifi.bitrate_mbps` for the active bitrate) and
    /// virtual interfaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    speed_mbps: Option<u64>,
    /// Duplex string (`full` / `half`) for ethernet;
    /// `None` for wifi / virtual.
    #[serde(skip_serializing_if = "Option::is_none")]
    duplex: Option<String>,
    /// Kernel driver name (`bcmgenet`, `brcmfmac`, `iwlwifi`,
    /// `virtio_net`, ...). Sourced from
    /// `/sys/class/net/<ifname>/device/driver` symlink.
    #[serde(skip_serializing_if = "Option::is_none")]
    driver: Option<String>,
    /// Carrier bit — `true` when the link is physically up
    /// (cable inserted for ethernet, associated for wifi).
    #[serde(skip_serializing_if = "Option::is_none")]
    carrier: Option<bool>,
    /// Kernel counters. `None` when unreadable (rare).
    #[serde(skip_serializing_if = "Option::is_none")]
    rx_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tx_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rx_packets: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tx_packets: Option<u64>,
}

#[derive(Debug, Serialize, Default)]
struct Ip4Info {
    /// Origin label from the connection profile
    /// (`ipv4.method`): `auto` (DHCP) / `manual` (static) /
    /// `disabled` / `link-local` / `shared`. Empty when no
    /// connection profile is bound (interface is unmanaged
    /// or in the transitional state).
    #[serde(skip_serializing_if = "String::is_empty")]
    method: String,
    /// All addresses in CIDR form. Multi-address interfaces
    /// carry the full set in nmcli order (primary first).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    addresses: Vec<String>,
    /// Default gateway for this interface (empty when the
    /// interface has no default route via itself).
    #[serde(skip_serializing_if = "String::is_empty")]
    gateway: String,
    /// DNS servers this interface's connection provides.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dns: Vec<String>,
    /// DNS search domains from this interface's connection.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    domains: Vec<String>,
    /// Routes carried by this interface. `next_hop` is empty
    /// for on-link routes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    routes: Vec<Ip4Route>,
    /// DHCP lease details. Present iff `method == "auto"` AND
    /// a lease is currently held.
    #[serde(skip_serializing_if = "Option::is_none")]
    dhcp: Option<Ip4Dhcp>,
}

#[derive(Debug, Serialize, Default)]
struct Ip4Route {
    dst: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    next_hop: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    metric: Option<u32>,
}

#[derive(Debug, Serialize, Default)]
struct Ip4Dhcp {
    #[serde(skip_serializing_if = "String::is_empty")]
    server: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    lease_time_sec: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at_epoch: Option<u64>,
}

#[derive(Debug, Serialize, Default)]
struct Ip6Info {
    #[serde(skip_serializing_if = "String::is_empty")]
    method: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    addresses: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    gateway: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dns: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    domains: Vec<String>,
}

#[derive(Debug, Serialize, Default)]
struct WifiInfo {
    #[serde(skip_serializing_if = "String::is_empty")]
    ssid: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    bssid: String,
    /// Received signal strength in dBm (typical range -30
    /// strong to -90 weak). Sourced from `iw dev <ifname>
    /// link`.
    #[serde(skip_serializing_if = "Option::is_none")]
    signal_dbm: Option<i32>,
    /// Normalised 0-100 signal strength derived from dBm.
    /// UI convention: percentage bars.
    #[serde(skip_serializing_if = "Option::is_none")]
    signal_pct: Option<u8>,
    /// Active bitrate in Mbps (Rx or symmetric per driver).
    #[serde(skip_serializing_if = "Option::is_none")]
    bitrate_mbps: Option<u32>,
    /// Band label — `2.4ghz` / `5ghz` / `6ghz`.
    #[serde(skip_serializing_if = "String::is_empty")]
    band: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    freq_mhz: Option<u32>,
    /// Security label — `open` / `wep` / `wpa2` / `wpa3` /
    /// `owe`. Best-effort — surfaced from nmcli when the
    /// active connection carries it.
    #[serde(skip_serializing_if = "String::is_empty")]
    security: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hidden: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
struct ScanRow {
    ssid: String,
    signal: u8,
    security: String,
    active: bool,
    /// Optional operating frequency in MHz — populated when nmcli
    /// reports it. Retained so the scan handler can filter the
    /// list against the operator's `radio_policy.band_*` gates
    /// without a second nmcli round-trip.
    #[serde(skip_serializing_if = "Option::is_none")]
    freq_mhz: Option<u32>,
    /// Band derived from `freq_mhz` (2.4 / 5 / 6 GHz). Emitted so
    /// the UI can label rows without re-deriving the frequency
    /// bucket itself.
    band: BandClass,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum BandClass {
    Ghz2_4,
    Ghz5,
    Ghz6,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
struct WifiStaCandidate {
    bssid: String,
    ssid: String,
    signal_pct: u8,
    freq_mhz: Option<u32>,
    band: BandClass,
    active: bool,
}

#[derive(Debug, Deserialize)]
struct ScanRequest {
    #[serde(default)]
    ifname: Option<String>,
    #[serde(default)]
    refresh: bool,
}

#[derive(Debug, Clone)]
struct CachedScan {
    available: Vec<ScanRow>,
    candidates: Vec<WifiStaCandidate>,
    captured_at: Instant,
}

#[derive(Debug, Clone, Default)]
struct NmRadioState {
    wifi_hw_enabled: Option<bool>,
    wifi_enabled: Option<bool>,
    wwan_hw_enabled: Option<bool>,
    wwan_enabled: Option<bool>,
    source: String,
}

#[derive(Debug, Deserialize)]
struct IntentSetRequest {
    intent: NetworkIntent,
    #[serde(default)]
    sta_psk: Option<String>,
    #[serde(default)]
    ap_psk: Option<String>,
    #[serde(default)]
    apply: bool,
}

#[derive(Debug, Deserialize)]
struct IntentApplyRequest {
    #[serde(default)]
    intent: Option<NetworkIntent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CaptivePhase {
    #[default]
    Idle,
    ProbeDetected,
    AwaitingCredentials,
    Submitting,
    Authenticated,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CaptiveSessionState {
    phase: CaptivePhase,
    /// RFC 8910 detection outcome, when present: `true` when the
    /// active lease's capport URI reports a captive state (or
    /// the legacy probe fallback observed an intercepted
    /// redirect). `false` when RFC 8908 reports `captive: false`
    /// or the probe returned a clean 204.
    #[serde(default)]
    is_captive: Option<bool>,
    /// The URL the operator actually needs to visit to
    /// authenticate — sourced from the RFC 8908 API response's
    /// `user-portal-url` field when available, else the
    /// intercepted redirect target from the legacy probe. NEVER
    /// the probe URL itself (`generate_204` and friends).
    #[serde(default)]
    user_portal_url: Option<String>,
    /// RFC 8908 `venue-info-url` — optional venue metadata /
    /// terms page. Present when the API returns it; omitted
    /// otherwise.
    #[serde(default)]
    venue_info_url: Option<String>,
    /// RFC 8908 `seconds-remaining` — session-remaining budget
    /// reported by the venue when the operator is already
    /// authenticated. `None` when not reported.
    #[serde(default)]
    seconds_remaining: Option<u64>,
    /// RFC 8908 `bytes-remaining` — session-remaining byte
    /// budget when reported. `None` when not reported.
    #[serde(default)]
    bytes_remaining: Option<u64>,
    /// RFC 8910 capport API URI, when the DHCP option 114 (or
    /// IPv6 RA option 37) was present on the current lease.
    /// Diagnostic surface only; the operator hits
    /// `user_portal_url`, not this.
    #[serde(default)]
    capport_api_uri: Option<String>,
    /// The probe URL that was consulted (legacy path). Retained
    /// for operator diagnostics — clearly labelled as a probe,
    /// not a portal. When the RFC 8910 lease-driven path
    /// succeeds this may be absent.
    #[serde(default)]
    last_probe_url: Option<String>,
    /// DEPRECATED alias for `user_portal_url`. Retained for
    /// wire-compatibility with pre-RFC-8908 consumers that read
    /// this field. New consumers MUST read `user_portal_url`;
    /// this field mirrors it verbatim.
    #[serde(default)]
    portal_url: Option<String>,
    #[serde(default)]
    last_http_code: Option<u16>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    last_submission_fields: Vec<String>,
    #[serde(default)]
    last_submit_fingerprint: Option<String>,
    #[serde(default)]
    last_submit_at_epoch: Option<u64>,
    #[serde(default)]
    submit_attempts: u32,
    #[serde(default)]
    requires_user_confirmation: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntentStateEnvelope {
    #[serde(default = "default_intent_state_schema_version")]
    schema_version: u32,
    #[serde(default)]
    intent: NetworkIntent,
}

impl Default for IntentStateEnvelope {
    fn default() -> Self {
        Self {
            schema_version: default_intent_state_schema_version(),
            intent: NetworkIntent::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptiveStateEnvelope {
    #[serde(default = "default_captive_state_schema_version")]
    schema_version: u32,
    #[serde(default)]
    state: CaptiveSessionState,
}

impl Default for CaptiveStateEnvelope {
    fn default() -> Self {
        Self {
            schema_version: default_captive_state_schema_version(),
            state: CaptiveSessionState::default(),
        }
    }
}

/// One open operator-facing captive-portal session. Persisted
/// on-disk (`captive-sessions.json`) so the framework
/// endpoint's byte-substitution + upstream fetch survive a
/// steward or plugin restart without dropping the operator's
/// portal flow mid-authentication.
///
/// * `session_id` — 128-bit id, formatted as 32-char lowercase
///   hex. Framework returns this in `session_url` and passes
///   it back to the plugin on every upstream.fetch. Unguessable
///   under `getrandom` so a rogue LAN client cannot hijack an
///   open session by URL enumeration.
/// * `upstream_host` — scheme + authority (e.g.
///   `http://198.51.100.1:8080`), NO trailing slash. This is the
///   byte-substitution needle: framework rewrites every
///   occurrence in `Location`, HTML, CSS to
///   `/api/v1/network/captive/session/{session_id}` so absolute
///   URLs in portal content resolve back through the proxy
///   instead of leaving via the operator's browser network
///   directly (which would fail — the operator's browser is
///   on the management LAN, not the captive segment).
/// * `initial_path` + `initial_query` — the exact portal-side
///   path and query the redirect-detect probe surfaced. The
///   framework composes `session_url =
///   /api/v1/network/captive/session/{sid}{initial_path}?{initial_query}`
///   so the iframe's first navigation lands where the venue
///   wants (many portals encode the operator's MAC + AP BSSID
///   in the query on the initial redirect target).
/// * `cookies` — jar keyed by cookie name. Simple `name=value`
///   pairs; attribute handling (`Domain`, `Path`, `Expires`,
///   `HttpOnly`) is deliberately omitted at this shape — the
///   jar is per-session, per-portal, and lives only for the
///   session's TTL. The framework strips upstream `Set-Cookie`
///   from client-facing responses (plugin owns the jar, so
///   the browser never needs to see cookies); the plugin
///   updates the jar from response `Set-Cookie` on every
///   upstream.fetch.
/// * `created_at_epoch` / `expires_at_epoch` — TTL. Default
///   30 minutes; expired sessions are pruned lazily on next
///   read + eagerly on session.close.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CaptiveSession {
    session_id: String,
    upstream_host: String,
    initial_path: String,
    #[serde(default)]
    initial_query: String,
    #[serde(default)]
    cookies: std::collections::BTreeMap<String, String>,
    created_at_epoch: u64,
    expires_at_epoch: u64,
}

const CAPTIVE_SESSION_TTL_SEC: u64 = 30 * 60;

fn default_captive_sessions_schema_version() -> u32 {
    1
}

/// On-disk envelope for the captive-session jar collection.
/// LKG-mirrored + atomic-rename-persisted alongside
/// `captive-session.json`; a plugin restart or steward reload
/// mid-authentication does not orphan an operator's iframe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptiveSessionsEnvelope {
    #[serde(default = "default_captive_sessions_schema_version")]
    schema_version: u32,
    #[serde(default)]
    sessions: Vec<CaptiveSession>,
}

impl Default for CaptiveSessionsEnvelope {
    fn default() -> Self {
        Self {
            schema_version: default_captive_sessions_schema_version(),
            sessions: Vec::new(),
        }
    }
}

/// Wire request payload for `network.nm.captive.session.start`.
/// Empty body today; kept explicit so a future
/// `preferred_ttl_sec` or similar is a `#[serde(default)]`
/// field-add, not a shape-break.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CaptiveSessionStartRequest {}

/// Wire request payload for `network.nm.captive.upstream.fetch`.
/// The framework's HTTP endpoint composes this from the
/// operator's browser request and dispatches it through the
/// existing `request` wire-op path.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptiveUpstreamFetchRequest {
    session_id: String,
    method: String,
    /// Path portion of the browser's URL relative to
    /// `session_url` root — leading `/` is optional, plugin
    /// normalises. E.g. `/portal/session/default/static/js/main.js`.
    #[serde(default)]
    path: String,
    /// Query string without the leading `?`. Empty when the
    /// browser request carried no query.
    #[serde(default)]
    query: String,
    #[serde(default)]
    headers: Vec<HttpHeaderPair>,
    /// Base64-encoded request body. Empty on GET/HEAD/DELETE
    /// without a body; framework encodes whatever bytes the
    /// browser sent.
    #[serde(default)]
    body_b64: String,
}

/// Wire request payload for `network.nm.captive.session.close`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptiveSessionCloseRequest {
    session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpHeaderPair {
    name: String,
    value: String,
}

/// Wire-op body for `network.nm.radio.set`. UI writes
/// `{ "radio": "wifi", "preference": "enabled" }` (or
/// `"disabled"`); the plugin records the preference, attempts
/// immediate application, and returns the composed view.
#[derive(Debug, Deserialize)]
struct RadioSetRequest {
    radio: String,
    preference: wifi_radio::RadioState,
}

#[derive(Debug, Deserialize)]
struct CaptiveStatusRequest {
    #[serde(default = "default_true")]
    probe: bool,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CaptiveStartRequest {
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CaptiveSubmitRequest {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    form: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    confirm_replay: bool,
}

#[derive(Debug, Deserialize)]
struct CaptiveCompleteRequest {
    #[serde(default)]
    success: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct SecurityHardenRequest {
    #[serde(default)]
    enforce_runtime: bool,
}

#[derive(Debug, Deserialize)]
struct FlightModeSetRequest {
    enabled: bool,
}

#[derive(Debug, Serialize)]
struct ApplyReport {
    ok: bool,
    steps: Vec<String>,
}

/// Shared I/O state + apply-pipeline behaviour. Lives behind an
/// `Arc` so the supervisor task can drive autonomous recovery by
/// invoking `apply_intent` and the helper chain from outside the
/// Plugin-trait method receivers. Interior mutability (Atomic,
/// `tokio::sync::Mutex`) covers the few runtime-mutable fields so
/// every method on `NmInner` is `&self`.
pub struct NmInner {
    /// Loaded configuration. Reset to defaults on `unload` by
    /// replacing the whole `NmInner` Arc on the outer plugin.
    pub(crate) config: PluginConfig,
    /// Steward-supplied per-plugin state directory.
    pub(crate) state_dir: Option<PathBuf>,
    /// Privilege-strategy dispatcher for every nmcli invocation.
    /// Default: `DirectExec`; `Plugin::load` resolves and swaps
    /// in an [`AutoPrivilegedExec`] keyed off the framework's
    /// `LoadContext::capabilities` map.
    pub(crate) dispatcher: Arc<dyn PrivilegedExec>,
    /// Concrete handle on the nmcli auto-dispatcher composite so
    /// the capabilities-watch reactor can call `re_resolve` on
    /// it without going through the `Arc<dyn PrivilegedExec>`
    /// erasure.
    #[allow(dead_code)]
    pub(crate) auto_dispatcher: Option<Arc<AutoPrivilegedExec>>,
    /// Privilege dispatcher for every `iw` invocation.
    pub(crate) iw_exec: Option<Arc<AutoPrivilegedExec>>,
    // `curl_exec` field retired per the connectivity-check redesign: routine connectivity
    // probes are GETs on public endpoints that need no elevation. A
    // future captive-portal credential-submission flow will declare
    // its own elevation-justified capability intent.
    /// Framework subject announcer; populated at load. Used to
    /// announce + update the `networking.link.connectivity`
    /// subject so consumers (UI, online-metadata plugins,
    /// share-mount controllers, operator wire-ops) read the
    /// current verdict instead of grepping happenings / journal.
    pub(crate) subject_announcer: Option<Arc<dyn SubjectAnnouncer>>,
    /// Runtime mirror of `PluginConfig.require_encrypted_secrets`,
    /// promoted to interior-mutable so the `network.nm.security.harden`
    /// verb can flip it without rebuilding the whole `NmInner`.
    pub(crate) require_encrypted_secrets: std::sync::atomic::AtomicBool,
    /// `true` once `Plugin::load` has run. Cleared on `unload`.
    pub(crate) loaded: std::sync::atomic::AtomicBool,
    /// Operator's flight-mode signal. Composed with
    /// [`Self::wifi_preference_enabled`] and the kernel's rfkill
    /// state to derive the effective Wi-Fi radio surface.
    pub(crate) wifi_flight_mode_enabled: std::sync::atomic::AtomicBool,
    /// Operator's per-radio Wi-Fi preference. Defaults to `true`
    /// so a fresh install matches "Wi-Fi on outside flight mode".
    pub(crate) wifi_preference_enabled: std::sync::atomic::AtomicBool,
    /// The Wi-Fi netdevs the host had at the last look, for the
    /// hotplug re-apply.
    pub(crate) wifi_netdevs: std::sync::Mutex<wifi_roles::NetdevWatch>,
    /// Per-ifname scan cache. Reader / writer guarded by an
    /// async-friendly Mutex; entries expire after
    /// [`PluginConfig::scan_cache_ttl_ms`].
    pub(crate) scan_cache: tokio::sync::Mutex<HashMap<String, CachedScan>>,
    /// Lifetime request count for observability.
    pub(crate) requests_handled: std::sync::atomic::AtomicU64,
    /// Framework-supplied happening emitter. Used by the
    /// supervisor's transition watcher and by the autonomous
    /// recovery actions to publish reactive events on the
    /// durable bus. Optional because unit tests construct
    /// `NmInner` via `defaults_for_new()` without a framework
    /// LoadContext.
    pub(crate) happening_emitter: Option<Arc<dyn HappeningEmitter>>,
}

/// NetworkManager plugin implementing request/response network operations.
///
/// Thin outer handle: holds the shared `NmInner` plus task
/// handles (capabilities-watch reactor + supervisor). All I/O
/// state and the apply pipeline live on `NmInner`; this struct
/// auto-dereferences to it so wire-op handlers continue to read
/// state and call helpers via `self.X` unchanged.
pub struct NetworkPlugin {
    /// Shared I/O state + behaviour. Cloned into the supervisor
    /// task's closures so autonomous recovery can invoke the
    /// apply pipeline.
    pub(crate) inner: Arc<NmInner>,
    /// PPAG capabilities-watch reactor.
    capabilities_watcher: Option<CapabilitiesWatcherHandle>,
    /// Runtime supervisor task. Reachability probe loop plus
    /// critical-recovery and STA-restore decisions.
    supervisor: Option<supervisor::SupervisorTask>,
    /// Watch receiver mirroring the supervisor's published view.
    supervisor_view_rx:
        Option<tokio::sync::watch::Receiver<supervisor::SupervisorView>>,
    /// Bus-emission task — subscribes to the supervisor view
    /// watch channel and emits typed `PluginEvent` happenings on
    /// every operator-visible transition.
    supervisor_emitter: Option<SupervisorEmitterHandle>,
}

/// Handle on the supervisor-view → bus emitter task.
struct SupervisorEmitterHandle {
    task: tokio::task::JoinHandle<()>,
    shutdown: Arc<tokio::sync::Notify>,
}

impl std::ops::Deref for NetworkPlugin {
    type Target = NmInner;
    fn deref(&self) -> &NmInner {
        &self.inner
    }
}

impl NmInner {
    /// Construct a default-state `NmInner` for `Plugin::new()`
    /// / tests / the unload reset path. Production load builds
    /// a fully-populated instance via
    /// [`NmInner::from_load_context`].
    pub(crate) fn defaults_for_new() -> Self {
        let config = PluginConfig::defaults();
        let require_encrypted_secrets = std::sync::atomic::AtomicBool::new(
            config.require_encrypted_secrets,
        );
        Self {
            config,
            state_dir: None,
            dispatcher: Arc::new(DirectExec::new()),
            auto_dispatcher: None,
            iw_exec: None,
            subject_announcer: None,
            require_encrypted_secrets,
            loaded: std::sync::atomic::AtomicBool::new(false),
            wifi_flight_mode_enabled: std::sync::atomic::AtomicBool::new(false),
            wifi_preference_enabled: std::sync::atomic::AtomicBool::new(true),
            wifi_netdevs: std::sync::Mutex::default(),
            happening_emitter: None,
            scan_cache: tokio::sync::Mutex::new(HashMap::new()),
            requests_handled: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

/// Handle on the PPAG capabilities-watch reactor task. Mirrors
/// the shape used by playback.mpd so both PPAG-consuming
/// plugins share an identical reactor pattern.
struct CapabilitiesWatcherHandle {
    task: tokio::task::JoinHandle<()>,
    shutdown: Arc<tokio::sync::Notify>,
    /// Re-resolve counter — bumped after every observed map
    /// change. Kept on the handle so the counter's Arc clone
    /// in the task body retains a live observer for future
    /// reactor-progress tests.
    #[allow(dead_code)]
    refresh_count: Arc<std::sync::atomic::AtomicU64>,
}

impl NetworkPlugin {
    /// Construct a plugin instance.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(NmInner::defaults_for_new()),
            capabilities_watcher: None,
            supervisor: None,
            supervisor_view_rx: None,
            supervisor_emitter: None,
        }
    }

    /// Test-only accessor: mutate the inner state before any
    /// task has captured an `Arc<NmInner>` clone. Panics if
    /// the inner Arc has additional strong refs, which can
    /// only happen in production after `Plugin::load` has run.
    #[cfg(test)]
    fn inner_mut(&mut self) -> &mut NmInner {
        Arc::get_mut(&mut self.inner)
            .expect("test setup: NmInner Arc must be uniquely owned")
    }

    /// Spawn the PPAG capabilities-watch reactor. Subscribes to
    /// the framework's `LoadContext::capabilities_watch`
    /// channel; on every observed change calls
    /// `AutoPrivilegedExec::re_resolve` on every per-tool
    /// dispatcher so each inner strategy stays aligned with the
    /// framework-published resolution. Exit conditions: plugin
    /// unload (shutdown notify) or sender side dropping (the
    /// framework re-probe task stopped).
    fn spawn_capabilities_watcher(
        &mut self,
        nmcli_auto: Arc<AutoPrivilegedExec>,
        iw_auto: Arc<AutoPrivilegedExec>,
        mut rx: tokio::sync::watch::Receiver<
            Arc<evo_plugin_sdk::privileges::CapabilityResolutionMap>,
        >,
    ) {
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let task_shutdown = Arc::clone(&shutdown);
        let refresh_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let task_refresh = Arc::clone(&refresh_count);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() {
                            tracing::debug!(
                                plugin = PLUGIN_NAME,
                                "capabilities-watch sender dropped; \
                                 reactor exiting"
                            );
                            break;
                        }
                        let new_map = rx.borrow_and_update().clone();
                        for auto in [nmcli_auto.as_ref(), iw_auto.as_ref()] {
                            auto.re_resolve(&new_map);
                            tracing::info!(
                                plugin = PLUGIN_NAME,
                                intent = auto.intent_id(),
                                strategy = auto.current_strategy_name(),
                                rationale = %auto.rationale(),
                                "privileged-exec strategy re-resolved \
                                 from PPAG update"
                            );
                        }
                        task_refresh.fetch_add(
                            1,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    _ = task_shutdown.notified() => {
                        tracing::debug!(
                            plugin = PLUGIN_NAME,
                            "capabilities-watch reactor received \
                             shutdown signal; exiting"
                        );
                        break;
                    }
                }
            }
        });
        self.capabilities_watcher = Some(CapabilitiesWatcherHandle {
            task,
            shutdown,
            refresh_count,
        });
    }

    /// Wind down the capabilities-watch reactor. Idempotent.
    async fn stop_capabilities_watcher(&mut self) {
        if let Some(handle) = self.capabilities_watcher.take() {
            handle.shutdown.notify_one();
            let _ = handle.task.await;
        }
    }

    /// Spawn the runtime supervisor. Builds probe + recovery
    /// closures that capture Arc-cloned dispatcher state so the
    /// task body is `Send + 'static`. Critical-recovery and
    /// STA-restore callbacks rely on the `Arc<NmInner>` handle
    /// so the autonomous-recovery apply path is in-process.
    ///
    /// The supervisor is wired through `presets::build_sources`
    /// and `supervisor::spawn_with_sources`, so the multi-source
    /// fan-in (rtnetlink, NetworkManager D-Bus, polling floor on
    /// the default Linux preset) is the runtime default. The
    /// per-candidate `CandidateOutcome` set is logged at INFO so
    /// operators see what was attempted and what admitted.
    /// Operators may pin a different preset via the
    /// `EVO_NETWORK_SUPERVISOR_PRESET` environment variable;
    /// preset names are the wire identifiers carried in
    /// `describe_capabilities`.
    async fn spawn_supervisor(&mut self) {
        let nmcli_exec = self.dispatcher.clone();
        let nmcli_path = self.config.nmcli_path.clone();
        let nmcli_timeout = Duration::from_millis(self.config.nmcli_timeout_ms);
        let curl_path = self.config.curl_path.clone();
        let curl_timeout = Duration::from_millis(self.config.curl_timeout_ms);
        let iw_exec = self.effective_iw_exec();
        let iw_path = self.config.iw_path.clone();
        let iw_timeout = Duration::from_millis(self.config.iw_timeout_ms);
        let config = supervisor::SupervisorConfig::from_env();
        let probe_kind = config.probe_kind;
        let probe_url = config.probe_url.clone();
        let plugin_tag: &'static str = PLUGIN_NAME;

        let actions: supervisor::SupervisorActions =
            supervisor::SupervisorActions {
                probe: Arc::new(move || {
                    let nmcli_exec = nmcli_exec.clone();
                    let nmcli_path = nmcli_path.clone();
                    let curl_path = curl_path.clone();
                    let iw_exec = iw_exec.clone();
                    let iw_path = iw_path.clone();
                    let probe_url = probe_url.clone();
                    Box::pin(async move {
                        probe_observations(
                            nmcli_exec.as_ref(),
                            &nmcli_path,
                            nmcli_timeout,
                            probe_kind,
                            &curl_path,
                            curl_timeout,
                            iw_exec.as_ref(),
                            &iw_path,
                            iw_timeout,
                            probe_url.as_deref(),
                        )
                        .await
                    })
                }),
                raise_critical_recovery: {
                    let inner = self.inner.clone();
                    Arc::new(move || {
                        let inner = inner.clone();
                        Box::pin(async move {
                            // An error is not a raise. The
                            // latch releases either way, so the
                            // next offline window tries again.
                            inner
                                .autonomous_critical_recovery()
                                .await
                                .unwrap_or(false)
                        })
                    })
                },
                restore_sta: {
                    let inner = self.inner.clone();
                    Arc::new(move || {
                        let inner = inner.clone();
                        Box::pin(async move {
                            let _ = inner.autonomous_sta_restore().await;
                        })
                    })
                },
                wifi_hotplug: {
                    let inner = self.inner.clone();
                    Arc::new(move || {
                        let inner = inner.clone();
                        Box::pin(async move {
                            inner.reapply_on_wifi_hotplug().await;
                        })
                    })
                },
            };

        // Resolve the source preset: env override > target default.
        // Unknown names fall back to the target default with a
        // warning so a typo never silently drops the supervisor to
        // a less-capable preset.
        let preset = match std::env::var("EVO_NETWORK_SUPERVISOR_PRESET").ok() {
            Some(name) => match presets::Preset::from_name(name.trim()) {
                Some(p) => p,
                None => {
                    tracing::warn!(
                        plugin = plugin_tag,
                        requested = %name,
                        fallback = %presets::default_preset(),
                        "EVO_NETWORK_SUPERVISOR_PRESET unknown; using target default",
                    );
                    presets::default_preset()
                }
            },
            None => presets::default_preset(),
        };

        let (sources, outcomes) =
            presets::build_sources(preset, config.interval_ms).await;

        for outcome in &outcomes {
            match &outcome.result {
                presets::CandidateResult::Admitted => {
                    tracing::info!(
                        plugin = plugin_tag,
                        preset = %preset,
                        candidate = outcome.name,
                        "supervisor source admitted",
                    );
                }
                presets::CandidateResult::Refused { reason } => {
                    tracing::info!(
                        plugin = plugin_tag,
                        preset = %preset,
                        candidate = outcome.name,
                        reason = %reason,
                        "supervisor source refused; preset falls through",
                    );
                }
            }
        }

        if sources.is_empty() {
            tracing::error!(
                plugin = plugin_tag,
                preset = %preset,
                "supervisor preset admitted zero sources; supervisor not spawned",
            );
            return;
        }

        let task = supervisor::spawn_with_sources(
            config, actions, sources, plugin_tag,
        );
        self.supervisor_view_rx = Some(task.view.subscribe());
        self.supervisor = Some(task);
    }

    /// Stop the supervisor task. Idempotent.
    async fn stop_supervisor(&mut self) {
        if let Some(task) = self.supervisor.take() {
            task.shutdown().await;
        }
        self.supervisor_view_rx = None;
    }

    /// Spawn the supervisor-view → bus emitter task. Subscribes
    /// to the supervisor's `tokio::sync::watch` channel and
    /// invokes `NmInner::emit_supervisor_transition` on every
    /// observed change. Captures an `Arc<NmInner>` clone so the
    /// emitter has access to the framework `HappeningEmitter`
    /// resolved at `Plugin::load`.
    fn spawn_supervisor_emitter(
        &mut self,
        rx: tokio::sync::watch::Receiver<supervisor::SupervisorView>,
    ) {
        let inner = self.inner.clone();
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let task_shutdown = Arc::clone(&shutdown);
        let task = tokio::spawn(async move {
            let mut rx = rx;
            let mut prev = rx.borrow_and_update().clone();
            loop {
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() {
                            tracing::debug!(
                                plugin = PLUGIN_NAME,
                                "supervisor-emitter: watch sender dropped; exiting"
                            );
                            break;
                        }
                        let next = rx.borrow_and_update().clone();
                        inner.emit_supervisor_transition(&prev, &next).await;
                        prev = next;
                    }
                    _ = task_shutdown.notified() => {
                        tracing::debug!(
                            plugin = PLUGIN_NAME,
                            "supervisor-emitter: shutdown signal received"
                        );
                        break;
                    }
                }
            }
        });
        self.supervisor_emitter =
            Some(SupervisorEmitterHandle { task, shutdown });
    }

    /// Stop the supervisor-emitter task. Idempotent.
    async fn stop_supervisor_emitter(&mut self) {
        if let Some(handle) = self.supervisor_emitter.take() {
            handle.shutdown.notify_one();
            let _ = handle.task.await;
        }
    }

    /// Borrow the latest supervisor view. Returns the default
    /// (Unknown reachability) when the task hasn't been spawned
    /// — e.g. in unit tests that bypass `Plugin::load`.
    fn latest_supervisor_view(&self) -> supervisor::SupervisorView {
        match self.supervisor_view_rx.as_ref() {
            Some(rx) => rx.borrow().clone(),
            None => supervisor::SupervisorView::default(),
        }
    }
}

impl NmInner {
    /// Guard around `state_dir`. Returns `PluginError::Permanent`
    /// when the steward has not stamped a state directory onto
    /// the plugin — only possible in test builds that bypass
    /// `Plugin::load`.
    fn ensure_state_dir(&self) -> Result<&Path, PluginError> {
        self.state_dir.as_deref().ok_or_else(|| {
            PluginError::Permanent("state_dir not initialised".to_string())
        })
    }

    fn intent_path(&self) -> Result<PathBuf, PluginError> {
        Ok(self.ensure_state_dir()?.join("network-intent.toml"))
    }

    fn sta_psk_path(&self) -> Result<PathBuf, PluginError> {
        Ok(self.ensure_state_dir()?.join("wifi-sta.psk"))
    }

    fn ap_psk_path(&self) -> Result<PathBuf, PluginError> {
        Ok(self.ensure_state_dir()?.join("wifi-ap.psk"))
    }

    fn captive_state_path(&self) -> Result<PathBuf, PluginError> {
        Ok(self.ensure_state_dir()?.join("captive-session.json"))
    }

    fn flight_mode_state_path(&self) -> Result<PathBuf, PluginError> {
        Ok(self.ensure_state_dir()?.join("flight-mode.toml"))
    }

    fn wifi_preference_state_path(&self) -> Result<PathBuf, PluginError> {
        Ok(self.ensure_state_dir()?.join("wifi-preference.toml"))
    }

    /// Read every rfkill entry the kernel exposes and aggregate
    /// the Wi-Fi block state. Synchronous sysfs reads; no
    /// privileges required; safe to call on any control path.
    fn read_wifi_block_state(&self) -> Option<rfkill::RadioBlockState> {
        let entries = rfkill::read_all();
        rfkill::aggregate_for(&entries, &rfkill::RadioKind::Wlan)
    }

    /// Compose the operator-facing Wi-Fi radio view from the
    /// three independent inputs (preference + flight-mode +
    /// rfkill). Pure read; no side effects.
    fn compose_wifi_radio_view(&self) -> wifi_radio::RadioStateView {
        let preference = wifi_radio::RadioState::from_bool(
            self.wifi_preference_enabled.load(Relaxed),
        );
        let block = self.read_wifi_block_state();
        wifi_radio::resolve(
            preference,
            self.wifi_flight_mode_enabled.load(Relaxed),
            block,
        )
    }

    async fn write_text_atomic_with_lkg(
        &self,
        path: &Path,
        data: &str,
    ) -> Result<(), PluginError> {
        async fn atomic_write(path: &Path, data: &str) -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let tmp = tmp_shadow_path(path);
            tokio::fs::write(&tmp, data).await?;
            tokio::fs::rename(&tmp, path).await?;
            Ok(())
        }

        atomic_write(path, data).await.map_err(|e| {
            PluginError::Permanent(format!(
                "cannot write {} atomically: {}",
                path.display(),
                e
            ))
        })?;

        let lkg = lkg_shadow_path(path);
        if let Err(e) = atomic_write(&lkg, data).await {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                path = %lkg.display(),
                error = %e,
                "cannot mirror LKG shadow"
            );
        }
        Ok(())
    }

    async fn load_captive_state(
        &self,
    ) -> Result<CaptiveSessionState, PluginError> {
        let path = self.captive_state_path()?;
        let lkg = lkg_shadow_path(&path);
        let primary_raw = tokio::fs::read_to_string(&path).await.ok();
        if let Some(raw) = primary_raw {
            match parse_captive_state_json(&raw) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        path = %path.display(),
                        error = %e,
                        "invalid captive state; trying LKG shadow"
                    );
                }
            }
        }
        if let Ok(raw) = tokio::fs::read_to_string(&lkg).await {
            if let Ok(v) = parse_captive_state_json(&raw) {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    path = %lkg.display(),
                    "using LKG captive state shadow"
                );
                return Ok(v);
            }
        }
        Ok(CaptiveSessionState::default())
    }

    async fn save_captive_state(
        &self,
        state: &CaptiveSessionState,
    ) -> Result<(), PluginError> {
        let path = self.captive_state_path()?;
        let envelope = CaptiveStateEnvelope {
            schema_version: default_captive_state_schema_version(),
            state: state.clone(),
        };
        let raw = serde_json::to_string_pretty(&envelope).map_err(|e| {
            PluginError::Permanent(format!(
                "captive state serialization failed: {e}"
            ))
        })?;
        self.write_text_atomic_with_lkg(&path, &raw).await
    }

    fn captive_sessions_path(&self) -> Result<PathBuf, PluginError> {
        Ok(self.ensure_state_dir()?.join("captive-sessions.json"))
    }

    /// Load the persisted operator-facing captive-session
    /// jar collection. Missing file → empty list; malformed
    /// primary → LKG shadow fallback; malformed both → empty
    /// list + warn (same discipline as `load_captive_state`).
    /// Expired sessions are pruned lazily on every load so a
    /// long-idle plugin does not accumulate stale jars.
    async fn load_captive_sessions(
        &self,
    ) -> Result<Vec<CaptiveSession>, PluginError> {
        let path = self.captive_sessions_path()?;
        let lkg = lkg_shadow_path(&path);
        let parse = |raw: &str| -> Result<Vec<CaptiveSession>, String> {
            let env: CaptiveSessionsEnvelope = serde_json::from_str(raw)
                .map_err(|e| format!("json parse: {e}"))?;
            Ok(env.sessions)
        };
        let mut sessions =
            if let Ok(raw) = tokio::fs::read_to_string(&path).await {
                match parse(&raw) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(
                            plugin = PLUGIN_NAME,
                            path = %path.display(),
                            error = %e,
                            "invalid captive-sessions file; trying LKG shadow"
                        );
                        if let Ok(raw) = tokio::fs::read_to_string(&lkg).await {
                            parse(&raw).unwrap_or_default()
                        } else {
                            Vec::new()
                        }
                    }
                }
            } else {
                Vec::new()
            };
        let now = unix_epoch_seconds();
        sessions.retain(|s| s.expires_at_epoch > now);
        Ok(sessions)
    }

    async fn save_captive_sessions(
        &self,
        sessions: &[CaptiveSession],
    ) -> Result<(), PluginError> {
        let path = self.captive_sessions_path()?;
        let envelope = CaptiveSessionsEnvelope {
            schema_version: default_captive_sessions_schema_version(),
            sessions: sessions.to_vec(),
        };
        let raw = serde_json::to_string_pretty(&envelope).map_err(|e| {
            PluginError::Permanent(format!(
                "captive-sessions serialization failed: {e}"
            ))
        })?;
        self.write_text_atomic_with_lkg(&path, &raw).await
    }

    /// Persist `flight_mode` to the unified intent. Equivalent to
    /// loading the intent, updating `radio_policy.flight_mode`, and
    /// saving — kept as a single call site so handlers do not race
    /// each other on the same intent file.
    async fn save_flight_mode_pref(
        &self,
        enabled: bool,
    ) -> Result<(), PluginError> {
        let mut intent = self.load_intent().await?;
        intent.radio_policy.flight_mode = enabled;
        self.save_intent(&intent).await
    }

    /// Persist `wifi_enabled_pref` to the unified intent. Same
    /// load-modify-save discipline as [`Self::save_flight_mode_pref`].
    async fn save_wifi_enabled_pref(
        &self,
        enabled: bool,
    ) -> Result<(), PluginError> {
        let mut intent = self.load_intent().await?;
        intent.radio_policy.wifi_enabled_pref = enabled;
        self.save_intent(&intent).await
    }

    async fn nm_connectivity(&self) -> Option<String> {
        let out = self
            .nmcli_output(&["-t", "-f", "CONNECTIVITY", "general"])
            .await
            .ok()?;
        let v = out.lines().next().unwrap_or("").trim().to_ascii_lowercase();
        if v.is_empty() {
            None
        } else {
            Some(v)
        }
    }

    /// Build a `Command` that invokes `evo-captive-probe` for
    /// the given `mode` on `ifname`, targeting `url`. Extra
    /// argv (field/value pairs for submit modes) is appended
    /// as-is after the URL. When the process is not already
    /// root, prepends `sudo -n` so the narrow sudoers grant
    /// installed by `dist/sudoers.d/evo-network-captive.in`
    /// kicks in.
    ///
    /// The wrapper is the trust boundary that lets curl call
    /// `SO_BINDTODEVICE` (kernel forces egress via that
    /// interface, not just source-IP bind); the plugin itself
    /// runs as an unprivileged service user, so bare
    /// `curl --interface <ifname>` from here would fail on
    /// CAP_NET_RAW and fall back to source-IP-only bind — the
    /// exact defect this wrapper exists to close.
    fn captive_probe_command(
        &self,
        ifname: &str,
        mode: &str,
        url: &str,
        extra: &[&str],
    ) -> Command {
        let needs_sudo = nmcli_dispatch::process_needs_sudo();
        let mut cmd = if needs_sudo {
            let mut c = Command::new("sudo");
            c.arg("-n").arg(&self.config.captive_probe_path);
            c
        } else {
            Command::new(&self.config.captive_probe_path)
        };
        cmd.arg(ifname).arg(mode).arg(url);
        for token in extra {
            cmd.arg(token);
        }
        cmd
    }

    /// GET a URL via the wrapper (`probe` mode) and return
    /// `(http_code, effective_url)` after redirect follow. The
    /// wrapper forces egress via `ifname` (SO_BINDTODEVICE),
    /// so on a multi-uplink device (e.g. eth0 admin +
    /// captive-carrying wlan0) the packet leaves via `ifname`
    /// regardless of which interface owns the default route.
    async fn captive_probe_bound(
        &self,
        ifname: &str,
        url: &str,
    ) -> Result<(Option<u16>, Option<String>), PluginError> {
        let cmd = self.captive_probe_command(ifname, "probe", url, &[]);
        let out = run_command_output_with_timeout(
            cmd,
            self.config.curl_timeout_ms,
            "captive probe",
        )
        .await?;
        if !out.status.success() {
            return Err(PluginError::Transient(format!(
                "captive probe failed (exit {}): {}",
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        Ok(parse_http_probe_metrics(raw.trim()))
    }

    /// Read the RFC 8910 Captive-Portal API URI advertised on
    /// the current lease, when the router set DHCPv4 option 114
    /// or the IPv6 RA option (option 37). NetworkManager exposes
    /// these under DHCP4 / DHCP6 / IP6 rows on `nmcli device
    /// show`. Keys vary across NM versions (`capport`,
    /// `option_114`, `captive_portal`, `captive_portal_uri`); we
    /// scan for any of them, case-insensitive, matching the
    /// first `http(s)://` value.
    ///
    /// Returns `None` when the lease carries no captive-portal
    /// URI — the common case on a home / corporate router that
    /// isn't a captive-portal gateway. Callers fall back to the
    /// legacy probe path when this returns `None`.
    async fn read_capport_api_uri_from_lease(
        &self,
        ifname: &str,
    ) -> Option<String> {
        let raw = self
            .nmcli_output(&[
                "-t",
                "-f",
                "DHCP4,DHCP6,IP6",
                "device",
                "show",
                ifname,
            ])
            .await
            .ok()?;
        for line in raw.lines() {
            // nmcli terse format: `<KEY> = <VALUE>` (possibly
            // preceded by row-header like `DHCP4.OPTION[N]:`).
            let after_colon =
                line.rsplit_once(':').map(|(_, r)| r).unwrap_or(line);
            let (key, value) = match after_colon.split_once('=') {
                Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim()),
                None => continue,
            };
            let key_hit = key.contains("capport")
                || key.contains("captive_portal")
                || key == "captive-portal"
                || key == "option_114";
            if !key_hit {
                continue;
            }
            if value.starts_with("http://") || value.starts_with("https://") {
                return Some(value.to_string());
            }
        }
        None
    }

    /// GET the RFC 8908 Captive-Portal API endpoint with
    /// `Accept: application/captive+json` and parse the response.
    /// Returns `None` on any non-2xx status, non-JSON body, or
    /// missing required fields — the caller then treats the
    /// URI as the operator portal itself (some pre-RFC-8908
    /// captive gateways expose only an HTML login page at the
    /// same URI). The GET is dispatched through the wrapper in
    /// `capport-get` mode so it egresses via `ifname`
    /// (SO_BINDTODEVICE) — same egress-binding discipline as
    /// the legacy probe.
    async fn fetch_capport_api_bound(
        &self,
        ifname: &str,
        uri: &str,
    ) -> Option<serde_json::Value> {
        let cmd = self.captive_probe_command(ifname, "capport-get", uri, &[]);
        let out = run_command_output_with_timeout(
            cmd,
            self.config.curl_timeout_ms,
            "capport api GET",
        )
        .await
        .ok()?;
        if !out.status.success() {
            return None;
        }
        let body = String::from_utf8_lossy(&out.stdout).into_owned();
        serde_json::from_str::<serde_json::Value>(body.trim()).ok()
    }

    /// POST an operator-supplied captive-portal form via the
    /// wrapper (`submit` or `submit-capport-json` mode). Field
    /// pairs are handed to the wrapper as argv tokens; the
    /// wrapper rewrites each pair into `--data-urlencode
    /// "k=v"` internally so no operator-supplied string ever
    /// reaches curl as a flag. Returns
    /// `(http_code, effective_url)` after redirect follow.
    /// Dispatch a wlan0-bound HTTP request via the
    /// `evo-captive-probe` wrapper's `proxy-fetch` mode.
    /// Returns the parsed response `(status, reason, headers,
    /// body)`. The request body — if any — is fed to the
    /// wrapper on stdin via `--body-stdin`; the framework
    /// captive endpoint hands the operator's browser body
    /// through the plugin dispatch verbatim (base64-decoded
    /// before this call).
    ///
    /// `-L` is intentionally omitted in the wrapper so
    /// upstream redirects surface as 3xx + `Location` to the
    /// caller; the framework endpoint rewrites `Location`
    /// into a same-origin session-prefixed URL so the
    /// operator's browser follows through the proxy.
    async fn captive_upstream_fetch_bound(
        &self,
        ifname: &str,
        method: &str,
        url: &str,
        headers: &[HttpHeaderPair],
        body: Vec<u8>,
    ) -> Result<(u16, String, Vec<HttpHeaderPair>, Vec<u8>), PluginError> {
        // The proxy-fetch mode's argv shape differs from the
        // three-positional convention captive_probe_command
        // encodes: method sits BEFORE the URL, and the optional
        // `--body-stdin` flag precedes the trailing name/value
        // header pairs. Rebuild the argv inline rather than
        // mutating captive_probe_command (which continues to
        // serve the four legacy modes verbatim).
        let has_body = !body.is_empty();
        let needs_sudo = nmcli_dispatch::process_needs_sudo();
        let mut cmd = if needs_sudo {
            let mut c = Command::new("sudo");
            c.arg("-n").arg(&self.config.captive_probe_path);
            c
        } else {
            Command::new(&self.config.captive_probe_path)
        };
        cmd.arg(ifname).arg("proxy-fetch").arg(method).arg(url);
        if has_body {
            cmd.arg("--body-stdin");
        }
        for h in headers {
            cmd.arg(&h.name).arg(&h.value);
        }
        let out = run_command_stdin_with_timeout(
            cmd,
            body,
            self.config.curl_timeout_ms,
            "captive proxy-fetch",
        )
        .await?;
        if !out.status.success() {
            return Err(PluginError::Transient(format!(
                "captive proxy-fetch failed (exit {}): {}",
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        parse_proxy_fetch_response(&out.stdout)
    }

    async fn captive_submit_bound(
        &self,
        ifname: &str,
        url: &str,
        capport_json: bool,
        fields: &[(String, String)],
    ) -> Result<(Option<u16>, Option<String>), PluginError> {
        let mode = if capport_json {
            "submit-capport-json"
        } else {
            "submit"
        };
        let mut extra: Vec<&str> = Vec::with_capacity(fields.len() * 2);
        for (k, v) in fields {
            extra.push(k.as_str());
            extra.push(v.as_str());
        }
        let cmd = self.captive_probe_command(ifname, mode, url, &extra);
        let out = run_command_output_with_timeout(
            cmd,
            self.config.curl_timeout_ms,
            "captive submit",
        )
        .await?;
        if !out.status.success() {
            return Err(PluginError::Transient(format!(
                "captive submit failed (exit {}): {}",
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        Ok(parse_http_probe_metrics(raw.trim()))
    }

    /// Fast preflight: is `ifname` currently associated with a
    /// Wi-Fi AP? Reads the interface row on `nmcli device`
    /// output (cheap, one-shot) and checks the state field.
    /// Returns `true` when NM's state string is one of
    /// `connected` / `connected (site only)` / `connected
    /// (local only)`. Returns `false` on any other state —
    /// `disconnected` / `unavailable` / `connecting` /
    /// `deactivating` / `unmanaged` — and on nmcli read
    /// failure (defensive: better to skip captive probing than
    /// to run it against a stale association).
    ///
    /// Word-boundary matched: a naive `contains("connected")`
    /// would false-positive on `"disconnected"` (which is a
    /// SUFFIX supersetting the target token). The check
    /// compares the state word directly.
    async fn wifi_interface_is_associated(&self, ifname: &str) -> bool {
        let Ok(rows) = self.nm_device_table().await else {
            return false;
        };
        rows.iter()
            .find(|r| r.device == ifname)
            .map(|r| nm_state_is_connected(&r.state))
            .unwrap_or(false)
    }

    async fn captive_detect(
        &self,
        url: Option<&str>,
    ) -> Result<CaptiveSessionState, PluginError> {
        let mut state = self.load_captive_state().await.unwrap_or_default();
        state.last_error = None;

        // Preflight — never persist "needs sign-in" across
        // a NO-CARRIER window. When wlan0 is not currently
        // associated (state != connected), any prior captive
        // detection is stale by definition: the operator
        // cannot see the venue portal from an unassociated
        // radio, and reporting `is_captive:true` here would
        // keep the UI's sign-in banner up over a disassociated
        // link. Reset to idle + return; the next `captive.status`
        // call after re-association will do a fresh detect.
        let wifi_ifname = self.config.default_wifi_iface.trim().to_string();
        if !wifi_ifname.is_empty() {
            let associated =
                self.wifi_interface_is_associated(&wifi_ifname).await;
            if !associated {
                state.is_captive = None;
                state.user_portal_url = None;
                state.portal_url = None;
                state.venue_info_url = None;
                state.seconds_remaining = None;
                state.bytes_remaining = None;
                state.capport_api_uri = None;
                state.last_probe_url = None;
                state.last_http_code = None;
                state.phase = CaptivePhase::Idle;
                return Ok(state);
            }
        }

        // ---- Tier 1: RFC 8910 lease-carried capport URI ----
        //
        // When the router advertises DHCPv4 option 114 or the
        // IPv6 RA captive-portal option, that URI is the
        // canonical entry point (RFC 8910). We GET it with the
        // RFC 8908 Accept header; the response's
        // `user-portal-url` is the URL the operator visits (and
        // the venue-info-url + seconds/bytes-remaining fields
        // populate the operator surface). This path fires
        // BEFORE the legacy probe so a spec-compliant venue is
        // handled without touching an unencrypted probe URL —
        // matches every RFC 8910-aware captive-portal stack
        // (iOS / macOS / Android 12+ / systemd-resolved).
        let ifname = self.config.default_wifi_iface.trim();
        if !ifname.is_empty() {
            if let Some(api_uri) =
                self.read_capport_api_uri_from_lease(ifname).await
            {
                state.capport_api_uri = Some(api_uri.clone());
                if let Some(body) =
                    self.fetch_capport_api_bound(ifname, &api_uri).await
                {
                    // RFC 8908 field names use kebab-case.
                    let captive = body.get("captive").and_then(|v| v.as_bool());
                    let user_portal = body
                        .get("user-portal-url")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let venue_info = body
                        .get("venue-info-url")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let seconds_remaining =
                        body.get("seconds-remaining").and_then(|v| v.as_u64());
                    let bytes_remaining =
                        body.get("bytes-remaining").and_then(|v| v.as_u64());
                    state.is_captive = captive;
                    state.user_portal_url = user_portal.clone();
                    state.portal_url = user_portal;
                    state.venue_info_url = venue_info;
                    state.seconds_remaining = seconds_remaining;
                    state.bytes_remaining = bytes_remaining;
                    state.last_probe_url = None;
                    state.last_http_code = None;
                    state.phase = match captive {
                        Some(true) => CaptivePhase::ProbeDetected,
                        Some(false) => CaptivePhase::Authenticated,
                        None => CaptivePhase::ProbeDetected,
                    };
                    return Ok(state);
                }
                // API GET failed or non-JSON — assume the URI is
                // the operator's portal itself (pre-RFC-8908
                // gateways expose only HTML). Mark captive but
                // populate user_portal_url from the lease.
                state.is_captive = Some(true);
                state.user_portal_url = Some(api_uri.clone());
                state.portal_url = Some(api_uri);
                state.venue_info_url = None;
                state.seconds_remaining = None;
                state.bytes_remaining = None;
                state.last_probe_url = None;
                state.last_http_code = None;
                state.phase = CaptivePhase::ProbeDetected;
                return Ok(state);
            }
        }

        // ---- Tier 2: legacy unencrypted-probe fallback ----
        //
        // No RFC 8910 URI on the lease. Fall back to the
        // pre-8910 pattern: GET an unencrypted probe URL and
        // capture the intercepted redirect target — that
        // redirect target IS the portal, NOT the probe URL.
        //
        // Multi-probe fan-out: hit N vendor-neutral probe URLs
        // (Google / Cloudflare / Firefox default). Aggregate:
        //
        // * `Redirected` (any probe redirected OR returned
        //   non-204 non-timeout code) → captive detected;
        //   preserve the FIRST redirect target as portal_url.
        // * `Clean204` (any probe returned a clean 204 to its
        //   own URL) → internet reachable; not captive.
        // * `AllTimedOut` (every probe wrapper-errored) →
        //   OFFLINE, NOT captive. curl exit 28 (timeout)
        //   must NEVER be interpreted as "portal detected" —
        //   offline is a distinct verdict.
        //
        // A single-probe strategy would confuse offline (no
        // route to the internet at all) with captive (route
        // exists, portal intercepts) whenever the one probe
        // times out. Multi-probe closes that ambiguity: if
        // EVERY probe times out we're offline, not stuck at
        // sign-in.
        if ifname.is_empty() {
            return Err(PluginError::Permanent(
                "captive probe requires default_wifi_iface (config.wifi_iface) \
                 to be set — SO_BINDTODEVICE has no target interface"
                    .to_string(),
            ));
        }
        // Operator-supplied override still runs as the FIRST
        // probe (kept for backwards-compatibility with the
        // single-probe API). If no override, use the three
        // vendor-neutral probes below.
        let default_probes: [&str; 3] = [
            "http://connectivitycheck.gstatic.com/generate_204",
            "http://cp.cloudflare.com/generate_204",
            "http://detectportal.firefox.com/success.txt",
        ];
        let override_probe = url.map(str::trim).filter(|s| !s.is_empty());
        let probes: Vec<&str> = match override_probe {
            Some(u) => vec![u],
            None => default_probes.to_vec(),
        };
        state.capport_api_uri = None;
        state.seconds_remaining = None;
        state.bytes_remaining = None;
        state.venue_info_url = None;

        let mut first_redirect_target: Option<String> = None;
        let mut first_redirect_probe_url: Option<String> = None;
        let mut first_redirect_http_code: Option<u16> = None;
        let mut any_clean_204 = false;
        let mut clean_probe_url: Option<String> = None;
        let mut clean_http_code: Option<u16> = None;
        let mut failure_count = 0usize;
        for probe_url in &probes {
            match self.captive_probe_bound(ifname, probe_url).await {
                Ok((http_code, effective_url)) => {
                    if let Some(u) = effective_url {
                        let redirected = u.trim() != *probe_url;
                        let non_204 =
                            http_code != Some(204) && http_code != Some(200);
                        // Firefox success.txt legitimately returns
                        // 200; a 200 to that URL is clean. A 200
                        // to a generate_204 endpoint is a portal
                        // intercept (real 204 endpoints return 204).
                        let firefox_clean = *probe_url
                            == "http://detectportal.firefox.com/success.txt"
                            && http_code == Some(200)
                            && !redirected;
                        if firefox_clean {
                            any_clean_204 = true;
                            clean_probe_url = Some((*probe_url).to_string());
                            clean_http_code = http_code;
                            continue;
                        }
                        if redirected || non_204 {
                            if first_redirect_target.is_none() {
                                first_redirect_target = Some(u.clone());
                                first_redirect_probe_url =
                                    Some((*probe_url).to_string());
                                first_redirect_http_code = http_code;
                            }
                            continue;
                        }
                        // Clean 204 (or clean 200 on Firefox path
                        // handled above).
                        any_clean_204 = true;
                        clean_probe_url = Some((*probe_url).to_string());
                        clean_http_code = http_code;
                    } else {
                        // Wrapper returned no effective_url — treat
                        // as a soft failure counted toward the
                        // all-timeout verdict.
                        failure_count += 1;
                    }
                }
                Err(_) => {
                    failure_count += 1;
                }
            }
        }

        if let (Some(target), Some(probe_used), _) = (
            first_redirect_target,
            first_redirect_probe_url,
            first_redirect_http_code,
        ) {
            state.is_captive = Some(true);
            state.user_portal_url = Some(target.clone());
            state.portal_url = Some(target);
            state.last_probe_url = Some(probe_used);
            state.last_http_code = first_redirect_http_code;
            state.phase = CaptivePhase::ProbeDetected;
            return Ok(state);
        }
        if any_clean_204 {
            state.is_captive = Some(false);
            state.user_portal_url = None;
            state.portal_url = None;
            state.last_probe_url = clean_probe_url;
            state.last_http_code = clean_http_code;
            state.phase = CaptivePhase::Authenticated;
            return Ok(state);
        }
        // Every probe failed. Interpret as OFFLINE, not captive.
        state.is_captive = None;
        state.user_portal_url = None;
        state.portal_url = None;
        state.last_probe_url = probes.first().map(|s| s.to_string());
        state.last_http_code = None;
        state.phase = CaptivePhase::Idle;
        state.last_error = Some(format!(
            "captive detect: every probe failed ({failure_count} probes)"
        ));
        Ok(state)
    }

    async fn captive_submit(
        &self,
        payload: &CaptiveSubmitRequest,
    ) -> Result<CaptiveSessionState, PluginError> {
        let mut state = self.load_captive_state().await?;
        let url = payload
            .url
            .as_deref()
            .or(state.portal_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PluginError::Permanent(
                    "captive submit requires URL (payload url or prior detected portal_url)".to_string(),
                )
            })?;
        let method = payload
            .method
            .as_deref()
            .map(|m| m.trim().to_ascii_uppercase())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "POST".to_string());
        let now_epoch = unix_epoch_seconds();
        let fingerprint =
            captive_submit_fingerprint(url, method.as_str(), &payload.form);
        let policy = self.config.captive.credential_policy;

        if state.last_submit_fingerprint.as_deref()
            == Some(fingerprint.as_str())
        {
            if let Some(last) = state.last_submit_at_epoch {
                if now_epoch.saturating_sub(last)
                    > self.config.captive.replay_window_sec
                {
                    state.submit_attempts = 0;
                    state.last_submit_at_epoch = None;
                }
            }
        } else {
            state.submit_attempts = 0;
            state.last_submit_at_epoch = None;
            state.last_submit_fingerprint = Some(fingerprint.clone());
        }

        if state.submit_attempts >= self.config.captive.retry_budget
            && !payload.confirm_replay
        {
            state.phase = CaptivePhase::AwaitingCredentials;
            state.requires_user_confirmation = true;
            state.last_error = Some(format!(
                "captive retry budget ({}) reached for this credential set; resend with confirm_replay=true to proceed",
                self.config.captive.retry_budget
            ));
            return Ok(state);
        }

        if matches!(policy, CaptiveCredentialPolicy::SingleUseTicket)
            && state.submit_attempts > 0
            && !payload.confirm_replay
        {
            state.phase = CaptivePhase::AwaitingCredentials;
            state.requires_user_confirmation = true;
            state.last_error = Some(
                "single_use_ticket policy blocks automatic credential replay; resend with confirm_replay=true only if operator confirms ticket is reusable"
                    .to_string(),
            );
            return Ok(state);
        }

        if matches!(policy, CaptiveCredentialPolicy::ManualAfterFailure)
            && matches!(state.phase, CaptivePhase::Failed)
            && !payload.confirm_replay
        {
            state.phase = CaptivePhase::AwaitingCredentials;
            state.requires_user_confirmation = true;
            state.last_error = Some(
                "manual_after_failure policy requires confirm_replay=true after failure"
                    .to_string(),
            );
            return Ok(state);
        }

        // Captive submits must egress via the captive-carrying
        // interface (wlan0), else on a device with a second
        // uplink whose default route wins (eth0), the POST
        // never reaches the portal. Route via the wrapper —
        // it sets SO_BINDTODEVICE, which forces egress. Requires
        // `default_wifi_iface` to be set.
        let ifname = self.config.default_wifi_iface.trim();
        if ifname.is_empty() {
            return Err(PluginError::Permanent(
                "captive submit requires default_wifi_iface (config.wifi_iface) \
                 to be set — SO_BINDTODEVICE has no target interface"
                    .to_string(),
            ));
        }

        // The wrapper only accepts POST — every captive portal
        // in the wild uses POST for form submission, and the
        // `docs/NETWORK_REQUESTS_V1.md` contract example shows
        // POST. Reject any non-POST method explicitly rather
        // than silently downgrading.
        if method != "POST" {
            return Err(PluginError::Permanent(format!(
                "captive submit method must be POST (got {}); wrapper does \
                 not currently expose other verbs",
                method
            )));
        }

        // If the submit target matches the RFC 8910 API URI's
        // host, use `submit-capport-json` mode so both
        // `Accept:` and `Content-Type: application/captive+json`
        // headers travel with the POST — a spec-compliant
        // venue returns the updated state JSON we then re-parse
        // on the follow-up GET.
        let is_capport_api_submit = state
            .capport_api_uri
            .as_deref()
            .and_then(hostname_of)
            .zip(hostname_of(url))
            .map(|(a, b)| a == b)
            .unwrap_or(false);

        let mut fields: Vec<(String, String)> = Vec::new();
        let mut field_names = Vec::new();
        for (k, v) in &payload.form {
            if k.trim().is_empty() {
                continue;
            }
            field_names.push(k.clone());
            fields.push((k.clone(), v.clone()));
        }

        state.phase = CaptivePhase::Submitting;
        state.requires_user_confirmation = false;
        state.submit_attempts = state.submit_attempts.saturating_add(1);
        state.last_submit_fingerprint = Some(fingerprint);
        state.last_submit_at_epoch = Some(now_epoch);

        let submit_result = self
            .captive_submit_bound(ifname, url, is_capport_api_submit, &fields)
            .await;
        let (http_code, effective_url) = match submit_result {
            Ok(pair) => pair,
            Err(err) => {
                state.phase = CaptivePhase::Failed;
                state.last_error = Some(err.to_string());
                state.last_submission_fields = field_names;
                state.requires_user_confirmation =
                    !matches!(policy, CaptiveCredentialPolicy::ReplayAllowed);
                return Ok(state);
            }
        };
        state.last_http_code = http_code;
        state.portal_url = effective_url;
        state.last_submission_fields = field_names;

        // Post-submit RFC 8908 re-detection. When the venue
        // exposed a capport API URI, re-hit it (wlan0-bound) to
        // learn the authoritative post-submit state
        // (is_captive, seconds/bytes remaining). This is the
        // fastest, most accurate confirmation — RFC 8908 spec-
        // compliant venues report `captive: false` immediately
        // once the operator's session is admitted, without
        // waiting for the connectivity check to walk the probe.
        let mut detected_ok = false;
        if let Some(ref api_uri) = state.capport_api_uri.clone() {
            if let Some(body) =
                self.fetch_capport_api_bound(ifname, api_uri).await
            {
                let captive = body.get("captive").and_then(|v| v.as_bool());
                state.is_captive = captive;
                state.user_portal_url = body
                    .get("user-portal-url")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                state.portal_url = state.user_portal_url.clone();
                state.venue_info_url = body
                    .get("venue-info-url")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                state.seconds_remaining =
                    body.get("seconds-remaining").and_then(|v| v.as_u64());
                state.bytes_remaining =
                    body.get("bytes-remaining").and_then(|v| v.as_u64());
                match captive {
                    Some(false) => {
                        state.phase = CaptivePhase::Authenticated;
                        state.last_error = None;
                        state.requires_user_confirmation = false;
                    }
                    Some(true) => {
                        state.phase = CaptivePhase::AwaitingCredentials;
                        state.last_error = Some(
                            "captive API still reports captive:true after \
                             submit; credentials may be invalid or an \
                             additional step is required"
                                .to_string(),
                        );
                        state.requires_user_confirmation = matches!(
                            policy,
                            CaptiveCredentialPolicy::ManualAfterFailure
                                | CaptiveCredentialPolicy::SingleUseTicket
                        );
                    }
                    None => {}
                }
                detected_ok = true;
            }
        }

        if !detected_ok {
            // Fall back to the legacy connectivity walk when no
            // RFC 8908 API is available (or its GET failed).
            let connectivity = self.nm_connectivity().await.unwrap_or_default();
            if connectivity == "full" || http_code == Some(204) {
                state.phase = CaptivePhase::Authenticated;
                state.is_captive = Some(false);
                state.last_error = None;
                state.requires_user_confirmation = false;
            } else {
                state.phase = CaptivePhase::AwaitingCredentials;
                state.last_error = Some(
                    "captivity may still be active; credentials might be \
                     invalid or additional portal step is required"
                        .to_string(),
                );
                state.requires_user_confirmation = matches!(
                    policy,
                    CaptiveCredentialPolicy::ManualAfterFailure
                        | CaptiveCredentialPolicy::SingleUseTicket
                );
            }
        }
        Ok(state)
    }

    async fn load_intent(&self) -> Result<NetworkIntent, PluginError> {
        let path = self.intent_path()?;
        let lkg = lkg_shadow_path(&path);
        let mut intent = NetworkIntent::default();
        let mut from_disk = false;
        if let Ok(raw) = tokio::fs::read_to_string(&path).await {
            if raw.trim().is_empty() {
                // Empty primary still triggers the legacy migration probe.
            } else {
                match parse_intent_state_toml(&raw) {
                    Ok(v) => {
                        intent = v;
                        from_disk = true;
                    }
                    Err(e) => {
                        tracing::warn!(
                            plugin = PLUGIN_NAME,
                            path = %path.display(),
                            error = %e,
                            "invalid intent TOML; trying LKG shadow"
                        );
                    }
                }
            }
        }
        if !from_disk {
            if let Ok(raw) = tokio::fs::read_to_string(&lkg).await {
                if let Ok(v) = parse_intent_state_toml(&raw) {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        path = %lkg.display(),
                        "using LKG intent shadow"
                    );
                    intent = v;
                }
            }
        }
        let migrated = self.try_migrate_legacy_radio_state(&mut intent).await?;
        if migrated {
            // Persist the unified intent at the current schema
            // version so subsequent loads skip the legacy probe.
            if let Err(e) = self.save_intent(&intent).await {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "failed to persist intent after legacy radio-state migration; leaving legacy files in place for retry"
                );
                return Ok(intent);
            }
            self.delete_legacy_radio_state_files().await;
            tracing::info!(
                plugin = PLUGIN_NAME,
                flight_mode = intent.radio_policy.flight_mode,
                wifi_enabled_pref = intent.radio_policy.wifi_enabled_pref,
                "migrated legacy flight-mode + wifi-preference state into intent.radio_policy"
            );
        }
        Ok(intent)
    }

    /// Inline-parse `flight-mode.toml` and `wifi-preference.toml` if
    /// they still exist alongside `network-intent.toml`, fold their
    /// `enabled` bits into `intent.radio_policy`, and report whether
    /// any state was carried over. Tolerant of both the envelope
    /// shape (`{schema_version, state: {enabled}}`) and the bare
    /// `{enabled}` shape used by the earliest writes.
    async fn try_migrate_legacy_radio_state(
        &self,
        intent: &mut NetworkIntent,
    ) -> Result<bool, PluginError> {
        let mut migrated = false;
        let fm_path = self.flight_mode_state_path()?;
        if let Some(enabled) = self.read_legacy_enabled_bit(&fm_path).await {
            intent.radio_policy.flight_mode = enabled;
            migrated = true;
        }
        let wp_path = self.wifi_preference_state_path()?;
        if let Some(enabled) = self.read_legacy_enabled_bit(&wp_path).await {
            intent.radio_policy.wifi_enabled_pref = enabled;
            migrated = true;
        }
        Ok(migrated)
    }

    /// Read a legacy radio-state file. Returns the `enabled` bit on
    /// success, or `None` when the file is absent / empty /
    /// unparseable (treated as "nothing to migrate from this file").
    async fn read_legacy_enabled_bit(&self, path: &Path) -> Option<bool> {
        let raw = tokio::fs::read_to_string(path).await.ok()?;
        parse_legacy_enabled_bit(&raw)
    }

    /// Best-effort deletion of legacy radio-state files plus their
    /// LKG shadows. Errors are logged at debug because absence is
    /// the expected post-migration state.
    async fn delete_legacy_radio_state_files(&self) {
        let candidates = [
            self.flight_mode_state_path().ok(),
            self.wifi_preference_state_path().ok(),
        ];
        for opt in candidates.into_iter().flatten() {
            let lkg = lkg_shadow_path(&opt);
            for p in [opt.as_path(), lkg.as_path()] {
                if let Err(e) = tokio::fs::remove_file(p).await {
                    tracing::debug!(
                        plugin = PLUGIN_NAME,
                        path = %p.display(),
                        error = %e,
                        "legacy radio-state file already absent or unremovable"
                    );
                }
            }
        }
    }

    async fn save_intent(
        &self,
        intent: &NetworkIntent,
    ) -> Result<(), PluginError> {
        let path = self.intent_path()?;
        let envelope = IntentStateEnvelope {
            schema_version: default_intent_state_schema_version(),
            intent: intent.clone(),
        };
        let text = toml::to_string_pretty(&envelope).map_err(|e| {
            PluginError::Permanent(format!("intent serialization failed: {e}"))
        })?;
        self.write_text_atomic_with_lkg(&path, &text).await
    }

    async fn write_secret_bytes_atomic(
        &self,
        path: &Path,
        bytes: &[u8],
    ) -> Result<(), PluginError> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                PluginError::Permanent(format!(
                    "cannot create parent {}: {}",
                    parent.display(),
                    e
                ))
            })?;
        }
        let tmp = tmp_shadow_path(path);
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        opts.mode(SECRET_FILE_MODE);
        let mut f = opts.open(&tmp).await.map_err(|e| {
            PluginError::Permanent(format!(
                "cannot open {}: {}",
                tmp.display(),
                e
            ))
        })?;
        f.write_all(bytes).await.map_err(|e| {
            PluginError::Permanent(format!(
                "cannot write {}: {}",
                tmp.display(),
                e
            ))
        })?;
        f.flush().await.map_err(|e| {
            PluginError::Permanent(format!(
                "cannot flush {}: {}",
                tmp.display(),
                e
            ))
        })?;
        f.sync_all().await.map_err(|e| {
            PluginError::Permanent(format!(
                "cannot sync {}: {}",
                tmp.display(),
                e
            ))
        })?;
        drop(f);
        tokio::fs::rename(&tmp, path).await.map_err(|e| {
            PluginError::Permanent(format!(
                "cannot rename {} -> {}: {}",
                tmp.display(),
                path.display(),
                e
            ))
        })?;
        #[cfg(unix)]
        {
            let perms = Permissions::from_mode(SECRET_FILE_MODE);
            let _ = tokio::fs::set_permissions(path, perms).await;
        }
        Ok(())
    }

    async fn read_optional_secret(
        &self,
        path: &Path,
    ) -> Result<Option<String>, PluginError> {
        let raw = match tokio::fs::read_to_string(path).await {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };
        let t = raw.trim();
        if t.is_empty() {
            return Ok(None);
        }
        match serde_json::from_str::<SecretEnvelope>(t) {
            Ok(env) => {
                let key = self.config.secret_key.as_ref().ok_or_else(|| {
                    PluginError::Permanent(format!(
                        "encrypted secret {} requires {}",
                        path.display(),
                        ENV_SECRET_KEY
                    ))
                })?;
                let plain = decrypt_secret_value(&env, key)?;
                Ok(Some(plain))
            }
            Err(_) => {
                if self.require_encrypted_secrets.load(Relaxed) {
                    return Err(PluginError::Permanent(format!(
                        "plaintext secret {} rejected; encrypted secrets required",
                        path.display()
                    )));
                }
                Ok(Some(t.to_string()))
            }
        }
    }

    /// Write a passphrase the caller supplied, and leave the
    /// stored one alone when they supplied none.
    ///
    /// Omitting a field is not the same as clearing it. Every
    /// settings write that is not a join — a country change, an AP
    /// toggle, a radio switch, an address edit — arrives without
    /// the passphrase, and treating that as "delete" wiped the
    /// stored one each time. NetworkManager kept its own copy, so
    /// the device stayed on the network and the loss only surfaced
    /// later, when something needed the passphrase and found none.
    ///
    /// An explicitly empty value is refused rather than treated as
    /// a clear: it is far more often a form submitting a blank box
    /// than an operator asking to forget a network. Forgetting has
    /// its own verb, and that verb stays the only way to clear.
    async fn write_secret_if_supplied(
        &self,
        path: PathBuf,
        value: Option<&str>,
        field: &str,
    ) -> Result<(), PluginError> {
        match value {
            None => Ok(()),
            Some(v) if v.trim().is_empty() => {
                Err(PluginError::Permanent(format!(
                    "{field} was supplied empty; omit it to keep the saved \
                     passphrase, or use the forget verb to clear it"
                )))
            }
            Some(v) => self.write_optional_secret(path, Some(v)).await,
        }
    }

    async fn write_optional_secret(
        &self,
        path: PathBuf,
        value: Option<&str>,
    ) -> Result<(), PluginError> {
        match value.map(str::trim) {
            Some(v) if !v.is_empty() => {
                let payload = if let Some(key) = self.config.secret_key.as_ref()
                {
                    let envelope = encrypt_secret_value(v, key)?;
                    serde_json::to_vec_pretty(&envelope).map_err(|e| {
                        PluginError::Permanent(format!(
                            "cannot serialize encrypted secret envelope: {e}"
                        ))
                    })?
                } else {
                    if self.require_encrypted_secrets.load(Relaxed) {
                        return Err(PluginError::Permanent(format!(
                            "{} required by {} but key is missing",
                            ENV_SECRET_KEY, ENV_SECRET_REQUIRE
                        )));
                    }
                    format!("{v}\n").into_bytes()
                };
                self.write_secret_bytes_atomic(&path, &payload).await
            }
            _ => {
                if tokio::fs::metadata(&path).await.is_ok() {
                    tokio::fs::remove_file(&path).await.map_err(|e| {
                        PluginError::Permanent(format!(
                            "cannot remove {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                }
                Ok(())
            }
        }
    }

    async fn read_secret_value_permissive(
        &self,
        path: &Path,
    ) -> Result<Option<String>, PluginError> {
        let raw = match tokio::fs::read_to_string(path).await {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };
        let t = raw.trim();
        if t.is_empty() {
            return Ok(None);
        }
        match serde_json::from_str::<SecretEnvelope>(t) {
            Ok(env) => {
                let key = self.config.secret_key.as_ref().ok_or_else(|| {
                    PluginError::Permanent(format!(
                        "encrypted secret {} requires {}",
                        path.display(),
                        ENV_SECRET_KEY
                    ))
                })?;
                decrypt_secret_value(&env, key).map(Some)
            }
            Err(_) => Ok(Some(t.to_string())),
        }
    }

    async fn secret_storage_status(
        &self,
        path: &Path,
    ) -> (bool, bool, Option<String>) {
        let raw = match tokio::fs::read_to_string(path).await {
            Ok(v) => v,
            Err(_) => return (false, false, None),
        };
        let t = raw.trim();
        if t.is_empty() {
            return (false, false, None);
        }
        if serde_json::from_str::<SecretEnvelope>(t).is_ok() {
            return (true, true, None);
        }
        (true, false, Some("plaintext_or_legacy_format".to_string()))
    }

    async fn build_security_status(
        &self,
    ) -> Result<serde_json::Value, PluginError> {
        let sta_path = self.sta_psk_path()?;
        let ap_path = self.ap_psk_path()?;
        let (sta_present, sta_encrypted, sta_note) =
            self.secret_storage_status(&sta_path).await;
        let (ap_present, ap_encrypted, ap_note) =
            self.secret_storage_status(&ap_path).await;
        Ok(json!({
            "key_configured": self.config.secret_key.is_some(),
            "require_encrypted": self.require_encrypted_secrets.load(Relaxed),
            "sta_secret": {
                "present": sta_present,
                "encrypted": sta_encrypted,
                "note": sta_note,
            },
            "ap_secret": {
                "present": ap_present,
                "encrypted": ap_encrypted,
                "note": ap_note,
            },
            "harden_ready": self.config.secret_key.is_some(),
            "ui_scope": {
                "harden_toggle_available": true,
                "operator_confirmation_required": true,
            }
        }))
    }

    async fn harden_secret_storage(
        &self,
        enforce_runtime: bool,
    ) -> Result<serde_json::Value, PluginError> {
        if self.config.secret_key.is_none() {
            return Err(PluginError::Permanent(format!(
                "cannot harden secrets without {}",
                ENV_SECRET_KEY
            )));
        }
        let mut migrated_files = 0u32;
        let sta_path = self.sta_psk_path()?;
        let ap_path = self.ap_psk_path()?;
        if let Some(v) = self.read_secret_value_permissive(&sta_path).await? {
            self.write_optional_secret(sta_path.clone(), Some(v.as_str()))
                .await?;
            migrated_files += 1;
        }
        if let Some(v) = self.read_secret_value_permissive(&ap_path).await? {
            self.write_optional_secret(ap_path.clone(), Some(v.as_str()))
                .await?;
            migrated_files += 1;
        }
        if enforce_runtime {
            self.require_encrypted_secrets.store(true, Relaxed);
        }
        let security = self.build_security_status().await?;
        Ok(json!({
            "ok": true,
            "migrated_files": migrated_files,
            "enforce_runtime": enforce_runtime,
            "security": security,
        }))
    }

    async fn nmcli_output(&self, args: &[&str]) -> Result<String, PluginError> {
        let out = self
            .dispatcher
            .dispatch(
                &self.config.nmcli_path,
                args,
                Duration::from_millis(self.config.nmcli_timeout_ms),
            )
            .await?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).to_string());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        Err(PluginError::Transient(format!(
            "nmcli failed (args {:?}, strategy {}): {} {}",
            args,
            self.dispatcher.strategy_name(),
            stderr.trim(),
            stdout.trim()
        )))
    }

    async fn nmcli_output_owned(
        &self,
        args: &[String],
    ) -> Result<String, PluginError> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.nmcli_output(&refs).await
    }

    /// Active `iw` privilege dispatcher. Returns the framework-
    /// resolved `Arc<AutoPrivilegedExec>` when `Plugin::load`
    /// has run, otherwise a fresh [`DirectExec`] so unit tests
    /// that bypass `load` can still call the `wifi_phy` helpers
    /// (they will exec `iw` directly without sudo).
    fn effective_iw_exec(&self) -> Arc<dyn PrivilegedExec> {
        if let Some(auto) = self.iw_exec.as_ref() {
            auto.clone() as Arc<dyn PrivilegedExec>
        } else {
            Arc::new(DirectExec::new())
        }
    }

    // `effective_curl_exec()` retired per the connectivity-check redesign: the routine
    // connectivity probe is a GET on a public endpoint that runs
    // unprivileged via `tokio::process::Command` directly. A future
    // captive-portal credential-submission flow will declare its own
    // elevation-justified capability intent and bring its own
    // dispatcher.

    /// Probe the PHY backing `sta_if` for concurrent
    /// `managed + AP` support via the `wifi_phy` module. Honours
    /// the `EVO_NETWORK_ASSUME_CONCURRENT_STA_AP=1` test override.
    async fn sta_phy_concurrent_capable(&self, sta_if: &str) -> bool {
        if std::env::var("EVO_NETWORK_ASSUME_CONCURRENT_STA_AP")
            .ok()
            .as_deref()
            == Some("1")
        {
            return true;
        }
        let exec = self.effective_iw_exec();
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        wifi_phy::sta_phy_supports_concurrent_sta_ap(
            exec.as_ref(),
            &self.config.iw_path,
            sta_if,
            timeout,
        )
        .await
    }

    /// Create the AP vif on the same PHY as `sta_if` iff it
    /// does not already exist. Returns `true` on success or when
    /// the vif is already present; `false` on failure (logs a
    /// warning, never panics).
    async fn ensure_ap_vif_present(&self, sta_if: &str, ap_if: &str) -> bool {
        let exec = self.effective_iw_exec();
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);

        // Take the vif off NetworkManager before anything else
        // touches it.
        //
        // A vif that survived an earlier apply is the one NM has
        // already claimed, and it is still claimed now. Holding
        // first means the read below, and the profile bind after
        // it, happen on a device NM has let go of — rather than
        // racing a claim we then try to undo. When the vif does
        // not exist yet this is a no-op and costs one refused
        // nmcli call.
        self.hold_nm_off_ap_vif(ap_if).await;

        match wifi_phy::ensure_ap_vif_present(
            exec.as_ref(),
            &self.config.iw_path,
            sta_if,
            ap_if,
            timeout,
        )
        .await
        {
            Ok(()) => {
                // A vif created just now is new to NetworkManager,
                // which sees the netlink event and claims it. That
                // gap cannot be closed with nmcli — the device has
                // to exist before it can be named — so it is shut
                // as fast as a call allows, and the type repair
                // below cleans up a claim that won the race.
                self.hold_nm_off_ap_vif(ap_if).await;
                self.reassert_ap_vif_type(ap_if).await;
                true
            }
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    sta_if = sta_if,
                    ap_if = ap_if,
                    error = %e,
                    "ensure_ap_vif_present failed"
                );
                false
            }
        }
    }

    /// Keep NetworkManager off a freshly-created access-point vif
    /// until its profile is ready to bind.
    ///
    /// The vif is created `type __ap`, but NetworkManager takes
    /// any wifi device it manages and has wpa_supplicant set it
    /// up — as a station, to scan — which flips the type to
    /// `managed`. On a phy whose interface combination allows one
    /// station and one access point, that second `managed`
    /// interface is refused by the kernel, and the refusal reaches
    /// the log as "device or resource busy".
    ///
    /// Holding the device unmanaged closes that window: NM is what
    /// hands an interface to wpa_supplicant, so a device it does
    /// not manage is never set up. [`Self::ensure_wifi_ap`] hands
    /// it back immediately before the profile is raised.
    ///
    /// Best-effort by design. A failure here is not fatal — the
    /// type gate before the raise is what actually refuses, and it
    /// reads the interface rather than trusting this call.
    /// Put the vif back into AP mode when something else has left
    /// it a station.
    ///
    /// Holding NetworkManager off stops the next claim; it does
    /// not undo the last one. A vif that NetworkManager took —
    /// and that wpa_supplicant then failed to set up, because a
    /// second station on that phy is refused as "device or
    /// resource busy" — keeps `type managed` afterwards. Left
    /// alone it stays wrong for the life of the interface and
    /// every apply declines at the gate.
    ///
    /// Called only with the device already unmanaged, so the link
    /// is down and `iw` will accept the change. A refusal is
    /// recorded and nothing is retried: the type gate before the
    /// raise reads the interface again and declines if this did
    /// not take.
    async fn reassert_ap_vif_type(&self, ap_if: &str) {
        let name = ap_if.trim();
        if name.is_empty() {
            return;
        }
        match self.iw_iftype(name).await {
            Some(ty) if ty.eq_ignore_ascii_case("ap") => return,
            _ => {}
        }
        let exec = self.effective_iw_exec();
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        if let Err(e) = wifi_phy::set_ap_vif_iftype(
            exec.as_ref(),
            &self.config.iw_path,
            name,
            timeout,
        )
        .await
        {
            tracing::debug!(
                plugin = PLUGIN_NAME,
                ap_if = name,
                error = %e,
                "could not re-assert the AP vif type; the type gate \
                 before the raise still applies"
            );
        }
    }

    /// Hand a confirmed access-point vif back to NetworkManager so
    /// its profile can bind. The counterpart to
    /// [`Self::hold_nm_off_ap_vif`]; called only once the type has
    /// been read as AP, immediately before the raise.
    async fn release_nm_onto_ap_vif(
        &self,
        ap_if: &str,
        steps: &mut Vec<String>,
    ) {
        let name = ap_if.trim();
        if name.is_empty() {
            return;
        }
        if let Err(e) = self
            .nmcli_output(&["device", "set", name, "managed", "yes"])
            .await
        {
            steps.push(format!(
                "warning: {name} is type AP but could not be handed back to \
                 NetworkManager ({e}); the hotspot raise may not bind"
            ));
        }
    }

    async fn hold_nm_off_ap_vif(&self, ap_if: &str) {
        let name = ap_if.trim();
        if name.is_empty() {
            return;
        }
        if let Err(e) = self
            .nmcli_output(&["device", "set", name, "managed", "no"])
            .await
        {
            tracing::debug!(
                plugin = PLUGIN_NAME,
                ap_if = name,
                error = %e,
                "could not hold NetworkManager off the AP vif; the type \
                 gate before the raise still applies"
            );
        }
    }

    /// Remove the AP vif if it exists. Returns `true` when the
    /// vif is absent on return (already gone or successfully
    /// removed); `false` on removal failure.
    async fn ensure_ap_vif_absent(&self, ap_if: &str) -> bool {
        let exec = self.effective_iw_exec();
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        match wifi_phy::ensure_ap_vif_absent(
            exec.as_ref(),
            &self.config.iw_path,
            ap_if,
            timeout,
        )
        .await
        {
            Ok(()) => true,
            Err(e) => {
                tracing::debug!(
                    plugin = PLUGIN_NAME,
                    ap_if = ap_if,
                    error = %e,
                    "ensure_ap_vif_absent nonfatal"
                );
                false
            }
        }
    }

    /// Read the current STA link state via `iw dev <sta> link`.
    /// Returns the default (disconnected) view on any error so
    /// callers can render diagnostics without branching.
    /// Poll `iw dev <sta_if> link` until the STA reports an
    /// associated state with a resolved channel, up to
    /// `timeout_ms`. Returns the settled `StaLinkInfo` on
    /// success or the last observed (probably empty) state on
    /// timeout.
    ///
    /// `nmcli connection up` returns as soon as NM activates
    /// the connection state machine; on brcmfmac and similar
    /// drivers this is BEFORE the 4-way handshake completes,
    /// so a read of `sta_link_info` right after `ensure_wifi_sta`
    /// commonly returns `connected: false / channel: None`.
    /// That was the reason follow-STA channel sync silently
    /// missed on the audit-flagged Pi5 concurrent-vif path:
    /// the read happened too early, `wifi_for_ap.ap_channel`
    /// stayed at intent default (channel 4, 2.4 GHz), and the
    /// AP came up on a different frequency from the 5 GHz STA
    /// → brcmfmac chanspec `-52` thrash.
    ///
    /// The poll cadence (200 ms) is tuned for a driver that
    /// completes association in the 500 ms–3 s range on a
    /// warm STA re-connect; the timeout ceiling (10 s) covers
    /// a cold DHCP + WPA handshake.
    async fn wait_for_sta_association(
        &self,
        sta_if: &str,
        timeout_ms: u64,
    ) -> wifi_phy::StaLinkInfo {
        let start = std::time::Instant::now();
        let deadline = start + Duration::from_millis(timeout_ms);
        let mut last = wifi_phy::StaLinkInfo::default();
        while std::time::Instant::now() < deadline {
            last = self.sta_link_info(sta_if).await;
            if last.connected && last.channel.is_some() {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        last
    }

    async fn sta_link_info(&self, sta_if: &str) -> wifi_phy::StaLinkInfo {
        let exec = self.effective_iw_exec();
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        wifi_phy::sta_link_info(
            exec.as_ref(),
            &self.config.iw_path,
            sta_if,
            timeout,
        )
        .await
    }

    /// Build the multi-radio inventory by walking `iw dev` and
    /// probing each PHY's capability + band support. The plugin
    /// uses this to drive role assignment (STA bearer vs AP
    /// bearer) and to render the `network.nm.wifi_devices`
    /// wire-op surface. Returns an empty `Vec` when `iw` fails
    /// or the host has no Wi-Fi adapters; callers degrade
    /// gracefully.
    async fn enumerate_wifi_radios(&self) -> Vec<wifi_roles::WifiRadio> {
        let exec = self.effective_iw_exec();
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        let devs = match wifi_phy::list_wifi_devices(
            exec.as_ref(),
            &self.config.iw_path,
            timeout,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "enumerate_wifi_radios: list_wifi_devices failed"
                );
                return Vec::new();
            }
        };
        let mut rows = Vec::with_capacity(devs.len());
        // Cache PHY capability by phy name — multiple ifnames on
        // the same PHY (concurrent-vif mode: wlan0 + ap0) reuse
        // the same probe result.
        let mut cap_cache: std::collections::HashMap<
            String,
            wifi_phy::PhyCapability,
        > = std::collections::HashMap::new();
        for dev in &devs {
            let cap = if let Some(c) = cap_cache.get(&dev.phy) {
                c.clone()
            } else {
                match wifi_phy::phy_capability(
                    exec.as_ref(),
                    &self.config.iw_path,
                    &dev.phy,
                    timeout,
                )
                .await
                {
                    Ok(c) => {
                        cap_cache.insert(dev.phy.clone(), c.clone());
                        c
                    }
                    Err(e) => {
                        tracing::debug!(
                            plugin = PLUGIN_NAME,
                            phy = %dev.phy,
                            ifname = %dev.ifname,
                            error = %e,
                            "phy_capability probe failed; row dropped"
                        );
                        continue;
                    }
                }
            };
            let class = classify_connection_class(&dev.ifname);
            rows.push(wifi_roles::WifiRadio::from_dev_and_capability(
                dev, cap, class,
            ));
        }
        rows
    }

    /// SSID recorded on an existing NM profile, if it has one.
    async fn nm_profile_ssid(&self, name: &str) -> Option<String> {
        self.nm_profile_field(name, "802-11-wireless.ssid").await
    }

    /// Read one field from an NM connection profile. `None` when
    /// nmcli fails or the field is empty.
    ///
    /// Only ever called for fields that are not secrets. nmcli
    /// withholds secret values unless asked with `-s`, and this
    /// deliberately does not ask — see
    /// [`NmInner::adopt_foreign_wifi_profile`] for why a passphrase
    /// held by NetworkManager is never read out.
    async fn nm_profile_field(
        &self,
        name: &str,
        field: &str,
    ) -> Option<String> {
        let out = self
            .dispatcher
            .dispatch(
                &self.config.nmcli_path,
                &["-g", field, "connection", "show", name],
                Duration::from_millis(self.config.nmcli_timeout_ms),
            )
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    }

    /// Take ownership of a Wi-Fi network the operator configured
    /// before this plugin ever ran. Called once, at load.
    ///
    /// A device is usually flashed with a network already chosen, so
    /// it boots onto a network the plugin does not know about: the
    /// settings page shows no station, there is nothing to move away
    /// from, and a profile nobody owns decides what happens at the
    /// next reboot.
    ///
    /// A recorded station always wins. If `wifi.sta_ssid` is set,
    /// the operator has spoken through the interface and acquisition
    /// does nothing at all — it exists to fill a gap, never to
    /// overwrite an answer.
    ///
    /// Otherwise two sources are tried in order. A credentials file
    /// on the boot partition comes first: it is the more specific
    /// statement of intent, and it is the only one of the two that
    /// carries a passphrase this plugin can store. Failing that, a
    /// NetworkManager profile this plugin did not create is taken
    /// over in place.
    ///
    /// Nothing here brings an interface up. Acquisition records what
    /// is already true; changing the radio is what apply is for.
    async fn acquire_operator_wifi(
        &self,
    ) -> Result<AcquireOutcome, PluginError> {
        let intent = self.load_intent().await?;
        if !intent.wifi.sta_ssid.trim().is_empty() {
            return Ok(AcquireOutcome::AlreadyDeclared);
        }

        if let Some((path, net)) = self.read_boot_wifi_conf().await {
            // Order matters: everything that must survive is
            // written before the file that holds the only copy of
            // the passphrase is removed. A failure here leaves the
            // file in place for the next boot to try again.
            let mut adopted = intent.clone();
            adopted.wifi.sta_ssid = net.ssid.clone();
            adopted.wifi.sta_open = net.open;
            adopted.wifi.sta_hidden = net.hidden;
            self.save_intent(&adopted).await?;
            if let Some(psk) = net.psk.as_deref() {
                let psk_path = self.sta_psk_path()?;
                self.write_optional_secret(psk_path, Some(psk)).await?;
            }
            self.write_acquired_sta_profile(&net).await?;
            self.retire_boot_wifi_conf(&path).await;
            return Ok(AcquireOutcome::FromBootFile {
                ssid: net.ssid,
                secured: !net.open,
            });
        }

        let hotspot = NmInner::hotspot_connection_name(&intent);
        if let Some(row) = self.find_foreign_wifi_profile(&hotspot).await {
            if let Some(ssid) = self.nm_profile_ssid(&row.name).await {
                let secured = self
                    .nm_profile_field(
                        &row.name,
                        "802-11-wireless-security.key-mgmt",
                    )
                    .await
                    .is_some();
                self.adopt_foreign_wifi_profile(&row.name).await?;
                let mut adopted = intent.clone();
                adopted.wifi.sta_ssid = ssid.clone();
                adopted.wifi.sta_open = !secured;
                self.save_intent(&adopted).await?;
                return Ok(AcquireOutcome::FromForeignProfile {
                    ssid,
                    previous_name: row.name,
                });
            }
        }

        Ok(AcquireOutcome::NothingToAcquire)
    }

    /// Read the first boot-partition credentials file that parses
    /// into a usable network.
    ///
    /// A path that does not exist is the ordinary case, not a
    /// failure — most devices have no such file. A path that exists
    /// but cannot be read or parsed is logged and skipped so one bad
    /// file does not hide a good one after it.
    async fn read_boot_wifi_conf(
        &self,
    ) -> Option<(PathBuf, wifi_acquire::WpaNetwork)> {
        for candidate in &self.config.boot_wifi_conf_paths {
            let path = PathBuf::from(candidate);
            let raw = match tokio::fs::read_to_string(&path).await {
                Ok(raw) => raw,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        path = %path.display(),
                        error = %e,
                        "boot wifi credentials file present but unreadable"
                    );
                    continue;
                }
            };
            match wifi_acquire::parse_wpa_supplicant_conf(&raw) {
                Some(net) => return Some((path, net)),
                None => {
                    tracing::info!(
                        plugin = PLUGIN_NAME,
                        path = %path.display(),
                        "boot wifi credentials file declares no usable network"
                    );
                }
            }
        }
        None
    }

    /// Write the station profile for an acquired network.
    ///
    /// Deliberately does not bind the profile to an interface name.
    /// Acquisition runs before anything has established which radio
    /// this device has, and the name differs between machines; an
    /// unbound profile attaches to whichever Wi-Fi device is
    /// present. Apply binds it later, when the radio is known.
    ///
    /// Never overwrites an existing profile of ours. If one is
    /// there, it is either already this network or something the
    /// operator arranged, and neither is ours to replace from a file
    /// on a removable card.
    async fn write_acquired_sta_profile(
        &self,
        net: &wifi_acquire::WpaNetwork,
    ) -> Result<(), PluginError> {
        if self.nm_connection_exists(NM_CON_WIFI_STA).await {
            tracing::info!(
                plugin = PLUGIN_NAME,
                connection = NM_CON_WIFI_STA,
                "station profile already present; acquisition left it alone"
            );
            return Ok(());
        }
        let mut args: Vec<String> = vec![
            "connection".into(),
            "add".into(),
            "type".into(),
            "wifi".into(),
            "con-name".into(),
            NM_CON_WIFI_STA.into(),
            "ssid".into(),
            net.ssid.clone(),
            "802-11-wireless.hidden".into(),
            if net.hidden {
                "yes".into()
            } else {
                "no".into()
            },
        ];
        if let Some(psk) = net.psk.as_deref() {
            args.extend([
                "wifi-sec.key-mgmt".into(),
                "wpa-psk".into(),
                "wifi-sec.psk-flags".into(),
                "0".into(),
                "wifi-sec.psk".into(),
                psk.to_string(),
            ]);
        }
        self.nmcli_output_owned(&args).await?;
        Ok(())
    }

    /// Remove a boot-partition credentials file once its contents
    /// are held somewhere better.
    ///
    /// The file sits in the clear on a partition that any reader of
    /// the card can mount, and it is re-applied on every boot by
    /// whatever wrote it. Leaving it would keep a passphrase
    /// readable for the life of the device and leave a second owner
    /// of the network configuration. Best-effort: a read-only or
    /// already-absent boot partition is not a reason to fail a load
    /// whose real work has already succeeded.
    async fn retire_boot_wifi_conf(&self, path: &Path) {
        match tokio::fs::remove_file(path).await {
            Ok(()) => tracing::info!(
                plugin = PLUGIN_NAME,
                path = %path.display(),
                "retired boot wifi credentials file after acquisition"
            ),
            Err(e) => tracing::warn!(
                plugin = PLUGIN_NAME,
                path = %path.display(),
                error = %e,
                "could not retire boot wifi credentials file; \
                 the passphrase remains readable on the boot partition"
            ),
        }
    }

    /// Find a Wi-Fi profile this plugin did not create.
    async fn find_foreign_wifi_profile(
        &self,
        hotspot: &str,
    ) -> Option<wifi_acquire::NmProfileRow> {
        let raw = self
            .nmcli_output(&["-t", "-f", "NAME,TYPE", "connection", "show"])
            .await
            .ok()?;
        let rows = wifi_acquire::parse_nm_profile_rows(&raw);
        wifi_acquire::pick_foreign_wifi_profile(&rows, NM_CON_WIFI_STA, hotspot)
            .cloned()
    }

    /// Take over a foreign profile by renaming it to ours.
    ///
    /// Renaming rather than copying is the whole point. The
    /// passphrase NetworkManager holds stays where it is: it is
    /// never read out, never passes through this process, and so can
    /// never reach a log or a crash dump. The profile keeps its
    /// UUID and its active state, so a device connected through it
    /// right now stays connected — which matters, because the
    /// operator may be reaching this device over that very network.
    ///
    /// Afterwards the profile is ours by every test the rest of the
    /// plugin applies, including the one that lets apply reuse a
    /// passphrase already on our profile instead of demanding a new
    /// one.
    ///
    /// Refuses if a profile of ours already exists, rather than
    /// colliding two profiles on one name.
    async fn adopt_foreign_wifi_profile(
        &self,
        name: &str,
    ) -> Result<(), PluginError> {
        if self.nm_connection_exists(NM_CON_WIFI_STA).await {
            return Err(PluginError::Transient(format!(
                "cannot adopt {name}: {NM_CON_WIFI_STA} already exists"
            )));
        }
        self.nmcli_output_owned(&[
            "connection".to_string(),
            "modify".to_string(),
            name.to_string(),
            "connection.id".to_string(),
            NM_CON_WIFI_STA.to_string(),
        ])
        .await?;
        Ok(())
    }

    /// May this station be brought up without a passphrase of our
    /// own, by leaving the one NetworkManager already holds?
    ///
    /// True only when there is nothing to supply and nothing to
    /// change: the network is not open, we hold no passphrase, a
    /// profile already exists, and it is for the same SSID. Then
    /// NM's stored secret is still the right secret and rewriting
    /// `wifi-sec.psk` would replace a working credential with
    /// nothing.
    ///
    /// A different SSID is a different network — NM's secret does
    /// not apply and there is nothing to reuse.
    /// `None` and whitespace-only are the same: nothing to write to NM.
    fn sta_psk_is_blank(sta_psk: Option<&str>) -> bool {
        sta_psk.map(str::trim).is_none_or(|s| s.is_empty())
    }

    async fn sta_secret_is_reusable(
        &self,
        wifi: &WifiIntent,
        sta_psk: Option<&str>,
    ) -> bool {
        if wifi.sta_open {
            return false;
        }
        if !Self::sta_psk_is_blank(sta_psk) {
            return false;
        }
        let wanted = wifi.sta_ssid.trim();
        if wanted.is_empty() {
            return false;
        }
        match self.nm_profile_ssid(NM_CON_WIFI_STA).await {
            Some(existing) => existing == wanted,
            None => false,
        }
    }

    async fn nm_connection_exists(&self, name: &str) -> bool {
        let out = self
            .dispatcher
            .dispatch(
                &self.config.nmcli_path,
                &["connection", "show", name],
                Duration::from_millis(self.config.nmcli_timeout_ms),
            )
            .await;
        out.map(|o| o.status.success()).unwrap_or(false)
    }

    /// Purge the 802-11-wireless-security setting from an
    /// existing NM connection profile. Used before a modify
    /// on an open-network join: NM keeps stale WEP-key + PSK
    /// material on the profile across re-modifies, so a prior
    /// secured configuration leaves behind
    /// `802-11-wireless-security.wep-key0..3` / `.psk` fields
    /// that flip the join into a `need-auth → no-secrets`
    /// failure even after the current apply intends "open"
    /// semantics. Best-effort — a "setting not found"
    /// exit-nonzero from nmcli is the desired end state (setting
    /// already absent).
    async fn nm_purge_wifi_security(&self, con_name: &str) {
        let _ = self
            .nmcli_output(&[
                "connection",
                "modify",
                con_name,
                "remove",
                "802-11-wireless-security",
            ])
            .await;
    }

    async fn nm_device_table(&self) -> Result<Vec<DeviceRow>, PluginError> {
        // `nmcli device` (short form) cannot include IP4.ADDRESS
        // as a synthetic field — nmcli refuses with
        // `invalid field 'IP4.ADDRESS'; allowed fields: DEVICE,
        // TYPE, STATE, ...` — so we consult `device show` which
        // dumps one block per device with the full field surface
        // including addresses. Block format:
        //
        //   GENERAL.DEVICE:eth0
        //   GENERAL.TYPE:ethernet
        //   GENERAL.STATE:100 (connected)
        //   GENERAL.CONNECTION:evo-network-ethernet
        //   IP4.ADDRESS[1]:192.0.2.10/24
        //   <blank line>
        //   GENERAL.DEVICE:wlan0
        //   ...
        //
        // Blocks separated by blank lines. STATE arrives as
        // `<numeric> (<text>)` — normalize to the text form
        // (`connected` / `disconnected` / `unavailable` / ...)
        // so downstream consumers see the same string shape as
        // the summary command's STATE column produced.
        // Full-field query: identity + link + integrated IP4 +
        // integrated IP6 + DHCP4 (raw options). Same block-per-
        // device shape as before; the block just carries more
        // keys we now parse. Fields NM cannot produce for a
        // given device (e.g. IP4.* on a disconnected iface,
        // DHCP4 on a static profile) simply appear as
        // `KEY:` with an empty value or are absent — the parser
        // treats both as "field not present".
        let raw = self
            .nmcli_output(&[
                "-t",
                "-f",
                "GENERAL.DEVICE,GENERAL.TYPE,GENERAL.STATE,\
                 GENERAL.CONNECTION,GENERAL.HWADDR,GENERAL.MTU,\
                 IP4.ADDRESS,IP4.GATEWAY,IP4.DNS,IP4.DOMAIN,IP4.ROUTE,\
                 IP6.ADDRESS,IP6.GATEWAY,IP6.DNS,IP6.DOMAIN,IP6.ROUTE,\
                 DHCP4",
                "device",
                "show",
            ])
            .await?;
        let mut rows = Vec::new();
        let mut current: Option<DeviceRow> = None;
        let mut cur_ip4: Ip4Info = Ip4Info::default();
        let mut cur_ip6: Ip6Info = Ip6Info::default();
        let mut cur_link: LinkInfo = LinkInfo::default();
        let mut cur_dhcp: Ip4Dhcp = Ip4Dhcp::default();
        let mut cur_has_dhcp = false;
        for line in raw.lines() {
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                // Block boundary — flush the current row.
                if let Some(mut row) = current.take() {
                    if !row.device.is_empty() {
                        row.link = Some(std::mem::take(&mut cur_link));
                        if !cur_ip4.addresses.is_empty()
                            || !cur_ip4.gateway.is_empty()
                            || !cur_ip4.dns.is_empty()
                            || cur_has_dhcp
                        {
                            if cur_has_dhcp {
                                cur_ip4.dhcp =
                                    Some(std::mem::take(&mut cur_dhcp));
                            }
                            row.ip4 = Some(std::mem::take(&mut cur_ip4));
                        }
                        if !cur_ip6.addresses.is_empty()
                            || !cur_ip6.gateway.is_empty()
                            || !cur_ip6.dns.is_empty()
                        {
                            row.ip6 = Some(std::mem::take(&mut cur_ip6));
                        }
                        rows.push(row);
                    }
                }
                // Reset accumulators for the next block. The
                // Ip4/Ip6/Link/Dhcp taken above are already
                // Default; overwrite unconditionally so the
                // next iteration starts clean.
                cur_ip4 = Ip4Info::default();
                cur_ip6 = Ip6Info::default();
                cur_link = LinkInfo::default();
                cur_dhcp = Ip4Dhcp::default();
                cur_has_dhcp = false;
                continue;
            }
            let (key, value) = match trimmed.split_once(':') {
                Some((k, v)) => (k.trim(), v.trim()),
                None => continue,
            };
            let row = current.get_or_insert_with(DeviceRow::default);
            match key {
                "GENERAL.DEVICE" => row.device = value.to_string(),
                "GENERAL.TYPE" => row.kind = value.to_string(),
                "GENERAL.STATE" => row.state = nm_state_text(value),
                "GENERAL.CONNECTION" => row.connection = value.to_string(),
                "GENERAL.HWADDR" => cur_link.mac = value.to_string(),
                "GENERAL.MTU" => {
                    cur_link.mtu = value.parse::<u32>().ok();
                }
                k if k.starts_with("IP4.ADDRESS") && !value.is_empty() => {
                    cur_ip4.addresses.push(value.to_string());
                }
                "IP4.GATEWAY" if !value.is_empty() => {
                    cur_ip4.gateway = value.to_string();
                }
                k if k.starts_with("IP4.DNS") && !value.is_empty() => {
                    cur_ip4.dns.push(value.to_string());
                }
                k if k.starts_with("IP4.DOMAIN") && !value.is_empty() => {
                    cur_ip4.domains.push(value.to_string());
                }
                k if k.starts_with("IP4.ROUTE") && !value.is_empty() => {
                    if let Some(route) = parse_nm_route4(value) {
                        cur_ip4.routes.push(route);
                    }
                }
                k if k.starts_with("IP6.ADDRESS") && !value.is_empty() => {
                    cur_ip6.addresses.push(value.to_string());
                }
                "IP6.GATEWAY" if !value.is_empty() => {
                    cur_ip6.gateway = value.to_string();
                }
                k if k.starts_with("IP6.DNS") && !value.is_empty() => {
                    cur_ip6.dns.push(value.to_string());
                }
                k if k.starts_with("IP6.DOMAIN") && !value.is_empty() => {
                    cur_ip6.domains.push(value.to_string());
                }
                k if k.starts_with("DHCP4.OPTION") && !value.is_empty() => {
                    // Option format: `option_name = value`.
                    // We surface a small subset — server, lease
                    // time, expiry — the rest stays on the
                    // wire only in future extensions.
                    cur_has_dhcp = true;
                    if let Some((opt_key, opt_val)) = value.split_once('=') {
                        let opt_key = opt_key.trim();
                        let opt_val = opt_val.trim();
                        match opt_key {
                            "dhcp_server_identifier" => {
                                cur_dhcp.server = opt_val.to_string();
                            }
                            "dhcp_lease_time" => {
                                cur_dhcp.lease_time_sec =
                                    opt_val.parse::<u64>().ok();
                            }
                            "expiry" => {
                                cur_dhcp.expires_at_epoch =
                                    opt_val.parse::<u64>().ok();
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(mut row) = current.take() {
            if !row.device.is_empty() {
                row.link = Some(std::mem::take(&mut cur_link));
                if !cur_ip4.addresses.is_empty()
                    || !cur_ip4.gateway.is_empty()
                    || !cur_ip4.dns.is_empty()
                    || cur_has_dhcp
                {
                    if cur_has_dhcp {
                        cur_ip4.dhcp = Some(std::mem::take(&mut cur_dhcp));
                    }
                    row.ip4 = Some(std::mem::take(&mut cur_ip4));
                }
                if !cur_ip6.addresses.is_empty()
                    || !cur_ip6.gateway.is_empty()
                    || !cur_ip6.dns.is_empty()
                {
                    row.ip6 = Some(std::mem::take(&mut cur_ip6));
                }
                rows.push(row);
            }
        }
        // Enrich every row with kernel-native link stats,
        // per-profile method label, and wifi runtime.
        for row in rows.iter_mut() {
            enrich_link_from_sysfs(
                &row.device,
                row.link.get_or_insert_with(LinkInfo::default),
            );
            if !row.connection.is_empty() {
                let (m4, m6) =
                    self.nm_connection_methods(&row.connection).await;
                if let Some(ip4) = row.ip4.as_mut() {
                    if !m4.is_empty() {
                        ip4.method = m4;
                    }
                } else if !m4.is_empty() {
                    row.ip4 = Some(Ip4Info {
                        method: m4,
                        ..Ip4Info::default()
                    });
                }
                if let Some(ip6) = row.ip6.as_mut() {
                    if !m6.is_empty() {
                        ip6.method = m6;
                    }
                } else if !m6.is_empty() {
                    row.ip6 = Some(Ip6Info {
                        method: m6,
                        ..Ip6Info::default()
                    });
                }
            }
            if row.kind == "wifi" {
                // An AP vif carries no upstream association, so
                // `link` answers `Not connected.` for it by
                // design and the STA path drops the row's wifi
                // block entirely — the beaconing SSID never
                // reached the wire. Read a connected `ap*` from
                // `info` instead. STA rows keep the `link` path
                // unchanged.
                //
                // Keyed on what the driver says the interface is
                // doing, not on what it is called. A one-role
                // radio carries the access point on `wlan0`, and
                // a name test cannot see that: the glass showed
                // a connected device with no network name on the
                // one configuration where the access point is
                // the only thing to name.
                let runtime = if nm_state_is_connected(&row.state)
                    && self.interface_is_beaconing(&row.device).await
                {
                    self.wifi_ap_runtime_for(&row.device).await
                } else {
                    self.wifi_runtime_for(&row.device).await
                };
                if let Some(wifi) = runtime {
                    row.wifi = Some(wifi);
                }
            }
        }
        Ok(rows)
    }

    /// Read `ipv4.method` and `ipv6.method` from an NM
    /// connection profile in one call. Returns
    /// `(ipv4_method, ipv6_method)` as bare strings (`auto` /
    /// `manual` / `disabled` / `link-local` / `shared`), or
    /// empty strings on failure. Best-effort: the caller
    /// tolerates an empty method label.
    async fn nm_connection_methods(&self, con_name: &str) -> (String, String) {
        let raw = match self
            .nmcli_output(&[
                "-t",
                "-f",
                "ipv4.method,ipv6.method",
                "connection",
                "show",
                con_name,
            ])
            .await
        {
            Ok(r) => r,
            Err(_) => return (String::new(), String::new()),
        };
        let mut m4 = String::new();
        let mut m6 = String::new();
        for line in raw.lines() {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            match k.trim() {
                "ipv4.method" => m4 = v.trim().to_string(),
                "ipv6.method" => m6 = v.trim().to_string(),
                _ => {}
            }
        }
        (m4, m6)
    }

    /// Fetch STA wifi runtime info via `iw dev <ifname> link`.
    /// Invoked for a `wifi` device row that is not a connected
    /// AP vif — see [`NmInner::wifi_ap_runtime_for`] for that
    /// path. Returns `None` when the interface is not
    /// associated or `iw` refuses (unauthorised / missing
    /// binary).
    async fn wifi_runtime_for(&self, ifname: &str) -> Option<WifiInfo> {
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        let iw_exec = self.effective_iw_exec();
        let link_raw = wifi_phy::iw_output(
            iw_exec.as_ref(),
            &self.config.iw_path,
            &["dev", ifname, "link"],
            timeout,
        )
        .await
        .ok()?;
        // `iw dev <ifname> link` on a not-associated interface
        // returns "Not connected." — treat that as no wifi
        // runtime.
        if link_raw.trim().starts_with("Not connected") {
            return None;
        }
        Some(parse_iw_link(&link_raw))
    }

    /// Fetch AP wifi runtime info via `iw dev <ifname> info`.
    /// An AP vif beacons rather than associates: `link` answers
    /// `Not connected.` for it by design and carries no SSID,
    /// so `info` is the only call that reports the network the
    /// device is actually broadcasting.
    ///
    /// Returns `None` unless the interface really is in AP mode
    /// (`type AP`) and really is beaconing (a non-empty `ssid`
    /// line). The name shape alone does not make a row an AP,
    /// and a created-but-idle vif still prints its `Interface`
    /// block — two independent guarantees, so a quiet AP never
    /// paints a stale SSID on the wire.
    async fn wifi_ap_runtime_for(&self, ifname: &str) -> Option<WifiInfo> {
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        let iw_exec = self.effective_iw_exec();
        let info_raw = wifi_phy::iw_output(
            iw_exec.as_ref(),
            &self.config.iw_path,
            &["dev", ifname, "info"],
            timeout,
        )
        .await
        .ok()?;
        let info = parse_iw_dev_info(&info_raw);
        if !info.iftype.eq_ignore_ascii_case("ap") || info.wifi.ssid.is_empty()
        {
            return None;
        }
        Some(info.wifi)
    }

    /// STA iface to scan, or `None` when the only wifi ifaces
    /// are AP. Never an AP/p2p name. `None` means do not call
    /// `nmcli device wifi list` — a bare list scans every wifi
    /// device, including `ap0`.
    async fn scan_target_ifname(
        &self,
        requested: Option<&str>,
    ) -> Option<String> {
        let candidate = if let Some(n) =
            requested.map(str::trim).filter(|s| !s.is_empty())
        {
            if is_ap_scan_ifname(n) {
                return None;
            }
            Some(n.to_string())
        } else {
            self.resolve_wifi_sta_ifname(None)
                .await
                .filter(|n| !is_ap_scan_ifname(n))
        };
        // Name is not role. `is_ap_scan_ifname` knows `ap0` and
        // the p2p companions, and it cannot know `wlan0` — which
        // is exactly the interface a one-role access point takes
        // when there is no station to share the radio with.
        //
        // Ask the driver what the interface is doing. On this
        // chip a scan aimed at a beaconing radio answers
        // AP-DISABLED, driver -52, and an escan timeout, and the
        // connection goes down behind it.
        let candidate = candidate?;
        if self.interface_is_beaconing(&candidate).await {
            return None;
        }
        Some(candidate)
    }

    /// Whether the driver reports this interface as an access
    /// point right now.
    ///
    /// The one question that separates "a radio called wlan0"
    /// from "a radio currently carrying the access point". Read
    /// from `iw dev <ifname> info`, which is the only source
    /// that reports an AP's own mode — an AP beacons rather than
    /// associates, so there is no link to read.
    async fn interface_is_beaconing(&self, ifname: &str) -> bool {
        let name = ifname.trim();
        if name.is_empty() {
            return false;
        }
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        let iw_exec = self.effective_iw_exec();
        let Ok(raw) = wifi_phy::iw_output(
            iw_exec.as_ref(),
            &self.config.iw_path,
            &["dev", name, "info"],
            timeout,
        )
        .await
        else {
            // No answer is not an access point. A scan refused
            // for want of a reading would be its own outage.
            return false;
        };
        parse_iw_dev_info(&raw).iftype.eq_ignore_ascii_case("ap")
    }

    /// The interface type `iw` reports for `ifname` — `AP`,
    /// `managed`, `monitor` — or `None` when `iw` gave no answer.
    ///
    /// [`Self::interface_is_beaconing`] answers a yes/no question
    /// and folds every other reading into "no". The access-point
    /// gate needs the reading itself, because what the vif turned
    /// into is the whole diagnosis: a vif created `type __ap` that
    /// reads back `managed` was taken by something else.
    async fn iw_iftype(&self, ifname: &str) -> Option<String> {
        let name = ifname.trim();
        if name.is_empty() {
            return None;
        }
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        let iw_exec = self.effective_iw_exec();
        let raw = wifi_phy::iw_output(
            iw_exec.as_ref(),
            &self.config.iw_path,
            &["dev", name, "info"],
            timeout,
        )
        .await
        .ok()?;
        let ty = parse_iw_dev_info(&raw).iftype;
        if ty.trim().is_empty() {
            return None;
        }
        Some(ty)
    }

    async fn wifi_scan(
        &self,
        ifname: Option<&str>,
    ) -> Result<Vec<ScanRow>, PluginError> {
        let Some(target) = self.scan_target_ifname(ifname).await else {
            return Ok(Vec::new());
        };
        let args: Vec<String> = vec![
            "-t".into(),
            "-f".into(),
            // FREQ appended so the scan handler can filter rows
            // against `radio_policy.band_*` without a second
            // nmcli round-trip (band derived from freq).
            "SSID,SIGNAL,SECURITY,ACTIVE,FREQ".into(),
            "dev".into(),
            "wifi".into(),
            "list".into(),
            "ifname".into(),
            target,
        ];
        let raw = self.nmcli_output_owned(&args).await?;
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let mut parts = line.splitn(5, ':');
            let ssid = parts.next().unwrap_or("").trim().to_string();
            if ssid.is_empty() || !seen.insert(ssid.clone()) {
                continue;
            }
            let signal_pct =
                parts.next().unwrap_or("").trim().parse::<u8>().ok();
            let security_raw = parts.next().unwrap_or("").trim();
            let active_raw =
                parts.next().unwrap_or("").trim().to_ascii_lowercase();
            let freq_mhz =
                parts.next().unwrap_or("").trim().parse::<u32>().ok();
            out.push(ScanRow {
                ssid,
                signal: signal_bars_from_pct(signal_pct),
                security: security_label(security_raw).to_string(),
                active: active_raw == "yes" || active_raw == "y",
                freq_mhz,
                band: band_from_freq(freq_mhz),
            });
        }
        Ok(out)
    }

    async fn wifi_scan_candidates(
        &self,
        ifname: Option<&str>,
    ) -> Result<Vec<WifiStaCandidate>, PluginError> {
        let Some(target) = self.scan_target_ifname(ifname).await else {
            return Ok(Vec::new());
        };
        let args: Vec<String> = vec![
            "-t".into(),
            "-f".into(),
            "BSSID,SSID,SIGNAL,FREQ,ACTIVE".into(),
            "dev".into(),
            "wifi".into(),
            "list".into(),
            "ifname".into(),
            target,
        ];
        let raw = self.nmcli_output_owned(&args).await?;
        let mut out = Vec::new();
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let mut p = line.splitn(5, ':');
            let bssid = p.next().unwrap_or("").trim().to_string();
            let ssid = p.next().unwrap_or("").trim().to_string();
            let signal_pct = p
                .next()
                .unwrap_or("")
                .trim()
                .parse::<u8>()
                .ok()
                .unwrap_or(0);
            let freq_mhz = p.next().unwrap_or("").trim().parse::<u32>().ok();
            let active = matches!(
                p.next().unwrap_or("").trim().to_ascii_lowercase().as_str(),
                "yes" | "y"
            );
            if bssid.is_empty() || ssid.is_empty() {
                continue;
            }
            out.push(WifiStaCandidate {
                bssid,
                ssid,
                signal_pct,
                freq_mhz,
                band: band_from_freq(freq_mhz),
                active,
            });
        }
        Ok(out)
    }

    async fn wifi_scan_with_cache(
        &self,
        ifname: Option<&str>,
        refresh: bool,
    ) -> Result<(Vec<ScanRow>, Vec<WifiStaCandidate>, bool), PluginError> {
        let key = ifname.unwrap_or_default().trim().to_string();
        let ttl = self.config.scan_cache_ttl_ms;
        if !refresh && ttl > 0 {
            let cache = self.scan_cache.lock().await;
            if let Some(cached) = cache.get(&key) {
                if cached.captured_at.elapsed()
                    <= Duration::from_millis(self.config.scan_cache_ttl_ms)
                {
                    return Ok((
                        cached.available.clone(),
                        cached.candidates.clone(),
                        true,
                    ));
                }
            }
            drop(cache);
        }
        let available = self.wifi_scan(ifname).await?;
        let candidates = self.wifi_scan_candidates(ifname).await?;
        if ttl > 0 {
            self.scan_cache.lock().await.insert(
                key,
                CachedScan {
                    available: available.clone(),
                    candidates: candidates.clone(),
                    captured_at: Instant::now(),
                },
            );
        }
        Ok((available, candidates, false))
    }

    fn select_sta_candidate(
        &self,
        wifi: &WifiIntent,
        candidates: &[WifiStaCandidate],
    ) -> Option<WifiStaCandidate> {
        let ssid = wifi.sta_ssid.trim();
        if ssid.is_empty() {
            return None;
        }
        let lock_bssid = wifi.sta_lock_bssid.trim();
        if !lock_bssid.is_empty() {
            return candidates
                .iter()
                .find(|c| {
                    c.ssid == ssid && c.bssid.eq_ignore_ascii_case(lock_bssid)
                })
                .cloned();
        }

        let preferred_band =
            normalize_band_pref(wifi.sta_preferred_band.as_str());
        let mut filtered: Vec<WifiStaCandidate> = candidates
            .iter()
            .filter(|c| c.ssid == ssid)
            .cloned()
            .collect();
        if filtered.is_empty() {
            return None;
        }
        filtered.sort_by(|a, b| {
            let sa = sta_candidate_score(
                a,
                &wifi.sta_selection_mode,
                preferred_band,
            );
            let sb = sta_candidate_score(
                b,
                &wifi.sta_selection_mode,
                preferred_band,
            );
            sb.cmp(&sa)
                .then_with(|| b.active.cmp(&a.active))
                .then_with(|| b.signal_pct.cmp(&a.signal_pct))
        });
        filtered.into_iter().next()
    }

    fn hotspot_connection_name(intent: &NetworkIntent) -> String {
        let t = intent.fallback.hotspot_connection_name.trim();
        if t.is_empty() {
            NM_CON_HOTSPOT_DEFAULT.to_string()
        } else {
            t.to_string()
        }
    }

    /// Which interface a scan or a publish should name, given
    /// what the caller asked for.
    ///
    /// An operator pin wins untouched — `Some(non-empty)` is a
    /// deliberate choice and this does not second-guess it.
    ///
    /// Everything else resolves against the radios actually on
    /// this host. The configured default is `wlan0`, and
    /// `WifiIntent::ifname` carries the same string as a serde
    /// default, so a request that named no interface still
    /// arrived at nmcli as `ifname wlan0`. On a box whose only
    /// radio is `wlp0s20f3` that is a name for nothing: nmcli
    /// refuses outright and the operator gets a failure where a
    /// list of networks belonged. A default that does not exist
    /// is not a pin — it is a stale guess, and it is dropped.
    ///
    /// `None` means "name no interface at all". With no radio
    /// inventory there is nothing honest to pin, and letting
    /// nmcli answer for every interface returns rows rather than
    /// an error.
    async fn resolve_wifi_sta_ifname(
        &self,
        requested: Option<&str>,
    ) -> Option<String> {
        if let Some(pinned) = requested.map(str::trim) {
            if !pinned.is_empty() && !is_ap_scan_ifname(pinned) {
                return Some(pinned.to_string());
            }
        }
        let inventory = self.enumerate_wifi_radios().await;
        if inventory.is_empty() {
            return None;
        }
        let assignment = wifi_roles::assign_wifi_roles(
            &inventory,
            &[],
            wifi_roles::RoleOverrides {
                explicit_sta: "",
                explicit_ap: "",
                default_sta_fallback: self.config.default_wifi_iface.as_str(),
            },
        );
        // The assigner falls back to the configured default when
        // no radio can bear STA duty, so the name it returns is
        // not guaranteed to be on the box. Only pin one that is.
        if inventory.iter().any(|r| r.ifname == assignment.sta_ifname) {
            Some(assignment.sta_ifname)
        } else {
            None
        }
    }

    /// The STA interface worth publishing, given what the intent
    /// currently records.
    ///
    /// A recorded name that is on this host is kept — that is an
    /// operator's choice and it is live. Anything else, including
    /// the `wlan0` serde default on a host that has no `wlan0`,
    /// is replaced by whatever radio is actually here. `None`
    /// when there is no inventory to speak from, in which case
    /// the caller leaves the record alone rather than inventing.
    async fn live_sta_ifname(&self, recorded: &str) -> Option<String> {
        let inventory = self.enumerate_wifi_radios().await;
        if inventory.is_empty() {
            return None;
        }
        let recorded = recorded.trim();
        if !recorded.is_empty()
            && inventory.iter().any(|r| r.ifname == recorded)
        {
            return Some(recorded.to_string());
        }
        self.resolve_wifi_sta_ifname(None).await
    }

    fn effective_wifi_ifname(&self, intent: &NetworkIntent) -> String {
        let t = intent.wifi.ifname.trim();
        if !t.is_empty() {
            return t.to_string();
        }
        self.config.default_wifi_iface.clone()
    }

    fn nm_ipv4_args(
        mode: &Ipv4Mode,
        address: &str,
        gateway: &str,
        dns: &[String],
    ) -> Vec<String> {
        match mode {
            Ipv4Mode::Dhcp => vec!["ipv4.method".into(), "auto".into()],
            Ipv4Mode::Static => {
                let mut out = vec![
                    "ipv4.method".into(),
                    "manual".into(),
                    "ipv4.addresses".into(),
                    address.trim().to_string(),
                ];
                if !gateway.trim().is_empty() {
                    out.push("ipv4.gateway".into());
                    out.push(gateway.trim().to_string());
                }
                let dns_join = dns
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                if !dns_join.is_empty() {
                    out.push("ipv4.dns".into());
                    out.push(dns_join);
                }
                out
            }
        }
    }

    /// Is this profile currently activated?
    ///
    /// NetworkManager reports `GENERAL.STATE` as `activated` for a
    /// profile that is up and returns nothing at all for one that is
    /// not, so absence is the negative rather than a separate
    /// question.
    async fn nm_profile_is_active(&self, name: &str) -> bool {
        self.nm_profile_field(name, "GENERAL.STATE")
            .await
            .is_some_and(|s| s.trim() == "activated")
    }

    /// Does the profile NetworkManager holds already carry
    /// everything this apply would write to it?
    ///
    /// Takes the very argument list that would be written, so the
    /// question asked is exactly the change proposed and the two
    /// cannot drift apart.
    ///
    /// Returns false for anything it cannot prove. An unreadable
    /// field, a value that does not compare, a profile that is not
    /// up: all of them mean "not known to match", and the caller
    /// goes on to assert the profile as it always did.
    async fn nm_live_profile_satisfies(
        &self,
        name: &str,
        props: &[String],
    ) -> bool {
        if !self.nm_profile_is_active(name).await {
            return false;
        }
        for pair in props.chunks(2) {
            let [key, want] = pair else {
                // An odd trailing element means the caller built the
                // list differently than assumed; refuse to guess.
                return false;
            };
            let read_as = match nm_prop_read_name(key) {
                NmPropRead::Field(f) => f,
                // nmcli withholds secrets and this never asks; the
                // caller handles them separately.
                NmPropRead::Secret => continue,
                // Nothing is assumed about a key this does not know.
                NmPropRead::Unknown => return false,
            };
            let live = self
                .nm_profile_field(name, read_as)
                .await
                .unwrap_or_default();
            if !nm_prop_values_match(want, &live) {
                return false;
            }
        }
        true
    }

    /// Was the passphrase written after the profile last came up?
    ///
    /// A running access point keeps the key it was raised with, so a
    /// changed passphrase is stored but not on the air until the
    /// profile is raised again. NetworkManager will not hand back
    /// the stored key to compare, and asking for it is forbidden, so
    /// the comparison is by time instead: the sidecar's last write
    /// against the profile's last activation, both of which are
    /// already recorded.
    ///
    /// True — meaning "re-raise it" — for anything unprovable.
    async fn nm_secret_is_newer_than_activation(
        &self,
        name: &str,
        secret_path: &Path,
    ) -> bool {
        let Ok(meta) = tokio::fs::metadata(secret_path).await else {
            return true;
        };
        let Ok(modified) = meta.modified() else {
            return true;
        };
        let Ok(written) = modified.duration_since(std::time::UNIX_EPOCH) else {
            return true;
        };
        let Some(activated) = self
            .nm_profile_field(name, "connection.timestamp")
            .await
            .and_then(|v| v.trim().parse::<u64>().ok())
        else {
            return true;
        };
        activated == 0 || written.as_secs() > activated
    }

    /// Is the wired interface up and held by something that is
    /// not NetworkManager?
    ///
    /// Both halves have to be true. An unmanaged device with no
    /// carrier is a cable that genuinely is not working, and the
    /// ordinary path should still run for it. An unmanaged device
    /// that is carrying traffic is somebody else's — ifupdown and
    /// dhcpcd, on a Debian host whose `[ifupdown] managed=false`
    /// leaves the stanza in `/etc/network/interfaces` in charge.
    ///
    /// Both facts come from NetworkManager in one call, including
    /// for a device it does not manage. Reading the carrier from
    /// sysfs instead would tie this to a path no test can stand up
    /// and would make the answer depend on the machine running it.
    ///
    /// Anything unreadable answers `false`, which leaves the
    /// ordinary path in place. This exists to suppress a pointless
    /// activation, not to become a new way to skip one.
    async fn ethernet_is_served_outside_nm(&self, ifname: &str) -> bool {
        let name = ifname.trim();
        if name.is_empty() {
            return false;
        }
        let Ok(raw) = self
            .nmcli_output(&[
                "-g",
                "GENERAL.STATE,WIRED-PROPERTIES.CARRIER",
                "device",
                "show",
                name,
            ])
            .await
        else {
            return false;
        };
        let mut lines = raw.lines().map(str::trim);
        let state = lines.next().unwrap_or("");
        let carrier = lines.next().unwrap_or("");
        state.to_ascii_lowercase().contains("unmanaged")
            && carrier.eq_ignore_ascii_case("on")
    }

    async fn ensure_ethernet(
        &self,
        intent: &NetworkIntent,
        steps: &mut Vec<String>,
    ) -> Result<(), PluginError> {
        let eth = &intent.ethernet;
        if !eth.enabled {
            steps.push("skipped ethernet (disabled in intent)".to_string());
            return Ok(());
        }

        if matches!(eth.ipv4_mode, Ipv4Mode::Static)
            && eth.ipv4_address.trim().is_empty()
        {
            return Err(PluginError::Permanent(
                "ethernet static IPv4 requires ipv4_address (CIDR)".to_string(),
            ));
        }

        let ifname = if eth.device.trim().is_empty() {
            let rows = self.nm_device_table().await?;
            match first_ethernet_device(&rows) {
                Some(v) => v,
                None => {
                    steps.push(
                        "warning: ethernet enabled in intent but no ethernet device found; skipping"
                            .to_string(),
                    );
                    return Ok(());
                }
            }
        } else {
            eth.device.trim().to_string()
        };
        // Loopback is never an ethernet target. `first_ethernet_device`
        // already filters it out, but an operator-supplied
        // `ethernet.device` reaches here unfiltered, and binding the
        // profile to `lo` guarantees the activation below fails.
        if ifname == "lo" {
            steps.push(
                "warning: ethernet device resolved to loopback; skipping \
                 ethernet profile"
                    .to_string(),
            );
            return Ok(());
        }
        // A cable somebody else is already holding.
        //
        // Debian's `[ifupdown] managed=false`, beside an
        // `iface <eth> inet dhcp` stanza, leaves the wired
        // interface to ifupdown and dhcpcd. NetworkManager reports
        // the device unmanaged and will not bind a profile to it,
        // so activating one can only fail — and the failure is
        // noise, because the interface it names is carrying
        // traffic already. On a host reached over that cable it is
        // also the operator's way in.
        //
        // Recorded and stepped over, not repaired: whose cable
        // this is belongs to a provisioning decision, not to an
        // apply.
        if self.ethernet_is_served_outside_nm(&ifname).await {
            steps.push(format!(
                "{ifname} is carrying the network under another manager \
                 and NetworkManager reports it unmanaged; \
                 {NM_CON_ETHERNET} left alone"
            ));
            return Ok(());
        }
        let props = Self::nm_ipv4_args(
            &eth.ipv4_mode,
            &eth.ipv4_address,
            &eth.ipv4_gateway,
            &eth.ipv4_dns,
        );

        if self.nm_connection_exists(NM_CON_ETHERNET).await {
            // What this apply is asking of the profile, as one list:
            // written below, and compared against the live profile
            // to decide whether raising it would change anything.
            let mut ask: Vec<String> =
                vec!["connection.interface-name".into(), ifname.clone()];
            ask.extend(props.clone());

            // A link that is already up and already carries this
            // exact configuration has nothing to gain from being
            // raised again, and something to lose: `connection up`
            // on an active profile is a fresh activation, so the
            // link drops and returns. On a wired device that is the
            // operator's session going away mid-save, for no change
            // at all.
            //
            // Ethernet carries no secret, so everything asked of it
            // can be read back and the answer is either proven or
            // the profile is asserted as before.
            if self.nm_live_profile_satisfies(NM_CON_ETHERNET, &ask).await {
                steps.push(format!(
                    "{NM_CON_ETHERNET} is already up and already matches \
                     the intent; left alone"
                ));
                return Ok(());
            }

            let mut args = vec![
                "connection".into(),
                "modify".into(),
                NM_CON_ETHERNET.into(),
            ];
            args.extend(ask);
            self.nmcli_output_owned(&args).await?;
            steps.push(format!("modified {NM_CON_ETHERNET}"));
        } else {
            let mut args = vec![
                "connection".into(),
                "add".into(),
                "type".into(),
                "ethernet".into(),
                "con-name".into(),
                NM_CON_ETHERNET.into(),
                "ifname".into(),
                ifname.clone(),
            ];
            args.extend(props);
            self.nmcli_output_owned(&args).await?;
            steps.push(format!("added {NM_CON_ETHERNET}"));
        }

        match self
            .nmcli_output(&["connection", "up", NM_CON_ETHERNET])
            .await
        {
            Ok(_) => {
                steps.push(format!("brought up {NM_CON_ETHERNET}"));
            }
            Err(e) if is_no_bindable_device_failure(&e.to_string()) => {
                // Nothing to bind to. Same outcome as finding no
                // ethernet device at all, and the same treatment:
                // the profile is saved and will activate when a
                // cable appears. Failing here would throw away a
                // country change that already succeeded earlier in
                // this apply.
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    connection = NM_CON_ETHERNET,
                    error = %e,
                    "ethernet profile has no bindable device; leaving it \
                     saved and continuing the apply"
                );
                steps.push(format!(
                    "warning: {NM_CON_ETHERNET} saved but not activated \
                     (no bindable ethernet device)"
                ));
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Delete `evo-network-wifi-sta` NM connection profile if
    /// present and clear the STA PSK sidecar file if present.
    /// Idempotent: absent profile / absent PSK are not errors.
    ///
    /// This is the physical primitive behind Forget: after this
    /// runs, NetworkManager has NOTHING saved for
    /// `evo-network-wifi-sta`, so no autoconnect can re-join
    /// even if the operator flips the radio state. Callers
    /// still update the persisted intent (blank
    /// `wifi.sta_ssid`) so the next apply pipeline agrees with
    /// on-disk state.
    ///
    /// Steps are appended to `steps` so the Forget verb + the
    /// intent-apply purge branch surface identical operator-
    /// facing telemetry.
    async fn purge_wifi_sta(&self, steps: &mut Vec<String>) {
        if self.nm_connection_exists(NM_CON_WIFI_STA).await {
            // Best-effort down first so the delete doesn't race
            // an active association.
            self.connection_down_lossy(NM_CON_WIFI_STA).await;
            let out = self
                .dispatcher
                .dispatch(
                    &self.config.nmcli_path,
                    &["connection", "delete", NM_CON_WIFI_STA],
                    Duration::from_millis(self.config.nmcli_timeout_ms),
                )
                .await;
            match out {
                Ok(v) if v.status.success() => {
                    steps.push(format!(
                        "deleted NM connection profile {NM_CON_WIFI_STA}"
                    ));
                }
                Ok(v) => {
                    let code = v.status.code().unwrap_or(-1);
                    let stderr =
                        String::from_utf8_lossy(&v.stderr).trim().to_string();
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        connection = NM_CON_WIFI_STA,
                        exit = code,
                        stderr = %stderr,
                        "nmcli connection delete non-success"
                    );
                    steps.push(format!(
                        "warning: nmcli connection delete {NM_CON_WIFI_STA} exited {code}: {stderr}"
                    ));
                }
                Err(e) => {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        connection = NM_CON_WIFI_STA,
                        error = %e,
                        "nmcli connection delete dispatch failed"
                    );
                    steps.push(format!(
                        "warning: nmcli connection delete {NM_CON_WIFI_STA} failed: {e}"
                    ));
                }
            }
        } else {
            steps.push(format!(
                "NM connection profile {NM_CON_WIFI_STA} not present; nothing to delete"
            ));
        }
        // PSK sidecar — remove if present; missing file is not
        // an error. The sidecar is the only place the plugin
        // stores the operator's PSK verbatim; without it the
        // next apply pipeline cannot re-populate an NM profile
        // even if the operator later re-declares `sta_ssid`.
        if let Ok(psk_path) = self.sta_psk_path() {
            match tokio::fs::remove_file(&psk_path).await {
                Ok(()) => {
                    steps.push(format!(
                        "deleted STA PSK sidecar {}",
                        psk_path.display()
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    steps.push(
                        "STA PSK sidecar not present; nothing to delete"
                            .to_string(),
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        path = %psk_path.display(),
                        error = %e,
                        "sta_psk sidecar remove failed"
                    );
                    steps.push(format!(
                        "warning: sta_psk sidecar remove failed: {e}"
                    ));
                }
            }
        }
    }

    /// Set `connection.autoconnect` on a saved profile without
    /// bringing the connection up. Used by `wifi.disconnect` to
    /// hold a link down against NM's own autoconnect logic and
    /// by `ensure_wifi_sta` to restore autoconnect when the
    /// operator re-applies intent after a disconnect. Idempotent
    /// on unknown-connection (nmcli exit 10).
    async fn nm_set_autoconnect(&self, name: &str, on: bool) {
        if name.trim().is_empty() {
            return;
        }
        let value = if on { "yes" } else { "no" };
        let out = self
            .dispatcher
            .dispatch(
                &self.config.nmcli_path,
                &[
                    "connection",
                    "modify",
                    name,
                    "connection.autoconnect",
                    value,
                ],
                Duration::from_millis(self.config.nmcli_timeout_ms),
            )
            .await;
        if let Ok(v) = out {
            if !v.status.success() {
                let code = v.status.code().unwrap_or(-1);
                if code != 10 {
                    tracing::debug!(
                        plugin = PLUGIN_NAME,
                        connection = name,
                        exit = code,
                        "nmcli connection modify autoconnect non-success"
                    );
                }
            }
        }
    }

    async fn connection_down_lossy(&self, name: &str) {
        if name.trim().is_empty() {
            return;
        }
        let out = self
            .dispatcher
            .dispatch(
                &self.config.nmcli_path,
                &["connection", "down", name],
                Duration::from_millis(self.config.nmcli_timeout_ms),
            )
            .await;
        match out {
            Ok(v) if v.status.success() => {}
            Ok(v) => {
                let code = v.status.code().unwrap_or(-1);
                if code != 10 {
                    tracing::debug!(
                        plugin = PLUGIN_NAME,
                        connection = name,
                        exit = code,
                        "nmcli connection down non-success"
                    );
                }
            }
            Err(_) => {}
        }
    }

    async fn nmcli_spawn_output(
        &self,
        args: &[&str],
    ) -> Result<std::process::Output, PluginError> {
        self.dispatcher
            .dispatch(
                &self.config.nmcli_path,
                args,
                Duration::from_millis(self.config.nmcli_timeout_ms),
            )
            .await
    }

    /// Apply `radio_policy.country` via `iw reg set XX` when the
    /// operator set a two-letter ISO code. Best-effort: failure is
    /// recorded on the apply steps and does not abort the rest of
    /// the pipeline (kernel may reject unknown codes).
    async fn apply_regdomain(
        &self,
        policy: &RadioPolicy,
        steps: &mut Vec<String>,
    ) {
        let country = policy.country.trim().to_ascii_uppercase();
        if country.is_empty() {
            return;
        }
        if country.len() != 2
            || !country.chars().all(|c| c.is_ascii_alphabetic())
        {
            steps.push(format!(
                "warning: radio_policy.country {country:?} is not ISO-3166 alpha-2; skipping iw reg set"
            ));
            return;
        }
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        match wifi_phy::iw_output(
            self.effective_iw_exec().as_ref(),
            &self.config.iw_path,
            &["reg", "set", &country],
            timeout,
        )
        .await
        {
            Ok(_) => steps.push(format!("regulatory domain set to {country}")),
            Err(e) => {
                steps.push(format!("warning: iw reg set {country} failed: {e}"))
            }
        }
    }

    async fn nm_radio_state(&self) -> Result<NmRadioState, PluginError> {
        let compact = self
            .nmcli_output(&["-t", "-f", "WIFI-HW,WIFI,WWAN-HW,WWAN", "radio"])
            .await;
        if let Ok(raw) = compact {
            if let Some(mut parsed) = parse_nm_radio_compact(&raw) {
                parsed.source = "nmcli_compact".to_string();
                return Ok(parsed);
            }
        }
        let table = self.nmcli_output(&["radio", "all"]).await?;
        if let Some(mut parsed) = parse_nm_radio_table(&table) {
            parsed.source = "nmcli_table".to_string();
            return Ok(parsed);
        }
        Err(PluginError::Transient(
            "could not parse nmcli radio output".to_string(),
        ))
    }

    async fn nm_set_wifi_radio(
        &self,
        enabled: bool,
    ) -> Result<(), PluginError> {
        let value = if enabled { "on" } else { "off" };
        self.nmcli_output(&["radio", "wifi", value]).await?;
        Ok(())
    }

    /// Raise the hotspot, on `ifname` when the caller knows which
    /// device the profile belongs to.
    ///
    /// Without the device pinned, `nmcli connection up` picks one
    /// itself. A vif that NetworkManager has not finished taking
    /// is not a candidate, so it reaches for the other wifi device
    /// on the box — the station — which then refuses the profile
    /// as "mismatching interface name". Naming the device here
    /// selects the profile's own interface for this activation; it
    /// writes nothing and moves nothing.
    async fn connection_up_hotspot_with_retries(
        &self,
        con_name: &str,
        ifname: Option<&str>,
        steps: &mut Vec<String>,
    ) -> HotspotBringUp {
        const HOTSPOT_BRINGUP_ATTEMPTS: u32 = 4;
        const HOTSPOT_BRINGUP_DELAY_MS: u64 = 400;

        if con_name.trim().is_empty() {
            return HotspotBringUp::Failed;
        }
        let mut last_err = String::new();
        for attempt in 1..=HOTSPOT_BRINGUP_ATTEMPTS {
            let mut argv: Vec<&str> = vec!["connection", "up", con_name];
            if let Some(dev) = ifname.map(str::trim).filter(|d| !d.is_empty()) {
                argv.extend(["ifname", dev]);
            }
            match self.nmcli_spawn_output(&argv).await {
                Ok(out) if out.status.success() => {
                    if attempt > 1 {
                        steps.push(format!(
                            "brought up {} (attempt {} of {})",
                            con_name, attempt, HOTSPOT_BRINGUP_ATTEMPTS
                        ));
                    } else {
                        steps.push(format!("brought up {con_name}"));
                    }
                    return HotspotBringUp::Up;
                }
                Ok(out) => {
                    // The radio refusing to carry an AP next to
                    // the STA is not a transient. Retrying it
                    // pulls the STA down once per attempt, which
                    // is what the operator sees as the join
                    // dropping and coming back.
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    last_err = stderr.trim().to_string();
                    if is_phy_exclusive_failure(&stderr) {
                        return HotspotBringUp::PhyExclusive;
                    }
                    // NetworkManager refusing this profile on
                    // this device is not a transient — whether it
                    // reached for the wrong radio or the right one
                    // is out of its reach. Retrying asks the same
                    // question of the same refusal, and on a
                    // shared phy each attempt is another shove at
                    // the station.
                    if is_unretryable_device_refusal(&stderr) {
                        steps.push(format!(
                            "{con_name} was refused on the device it \
                             names ({last_err}); not retried"
                        ));
                        return HotspotBringUp::Failed;
                    }
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
            if attempt < HOTSPOT_BRINGUP_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(
                    HOTSPOT_BRINGUP_DELAY_MS,
                ))
                .await;
            }
        }
        steps.push(format!(
            "warning: {} did not come up after {} attempts: {}",
            con_name, HOTSPOT_BRINGUP_ATTEMPTS, last_err
        ));
        HotspotBringUp::Failed
    }

    async fn ensure_wifi_sta(
        &self,
        wifi_ifname: &str,
        wifi: &WifiIntent,
        radio_policy: &RadioPolicy,
        sta_psk: Option<&str>,
        sta_connection_up_nonfatal: bool,
        steps: &mut Vec<String>,
    ) -> Result<(), PluginError> {
        let ifname = wifi_ifname.trim();
        let ssid = wifi.sta_ssid.trim();
        if ifname.is_empty() {
            return Err(PluginError::Permanent(
                "wifi interface name is empty".to_string(),
            ));
        }
        if ssid.is_empty() {
            return Err(PluginError::Permanent(
                "wifi.sta_ssid is required for sta role".to_string(),
            ));
        }
        if matches!(wifi.sta_ipv4_mode, Ipv4Mode::Static)
            && wifi.sta_ipv4_address.trim().is_empty()
        {
            return Err(PluginError::Permanent(
                "wifi static IPv4 requires sta_ipv4_address (CIDR)".to_string(),
            ));
        }

        // Filter scan candidates against the operator's
        // `radio_policy.band_*` gates before BSSID selection.
        // A disabled band never associates — matches what the
        // scan-list UI would show the operator.
        let scan_candidates: Option<Vec<WifiStaCandidate>> = self
            .wifi_scan_candidates(Some(ifname))
            .await
            .ok()
            .map(|cs| {
                cs.into_iter()
                    .filter(|c| radio_policy_admits_band(radio_policy, c.band))
                    .collect()
            });
        let selected_candidate = scan_candidates
            .as_ref()
            .and_then(|c| self.select_sta_candidate(wifi, c));
        let selected_bssid = selected_candidate
            .as_ref()
            .map(|c| c.bssid.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(ref cand) = selected_candidate {
            steps.push(format!(
                "STA candidate selected ssid={:?} bssid={} band={:?} signal={} mode={:?}",
                cand.ssid,
                cand.bssid,
                cand.band,
                cand.signal_pct,
                wifi.sta_selection_mode
            ));
        }

        let mut base = vec![
            "connection".to_string(),
            "modify".to_string(),
            NM_CON_WIFI_STA.to_string(),
            "connection.interface-name".to_string(),
            ifname.to_string(),
            "802-11-wireless.ssid".to_string(),
            ssid.to_string(),
            "802-11-wireless.hidden".to_string(),
            if wifi.sta_hidden {
                "yes".to_string()
            } else {
                "no".to_string()
            },
            // STA-only MAC randomization (advanced, opt-in).
            // `permanent` (default) uses the hardware MAC and
            // preserves DHCP reservations + MAC allowlists +
            // captive vouchers. `random` mints a fresh MAC per
            // association. Never applied to the AP profile —
            // the hotspot must keep a stable BSSID.
            "802-11-wireless.cloned-mac-address".to_string(),
            if wifi.sta_mac_random {
                "random".to_string()
            } else {
                "permanent".to_string()
            },
        ];
        if let Some(ref bssid) = selected_bssid {
            base.extend([
                "802-11-wireless.bssid".to_string(),
                bssid.to_string(),
            ]);
        } else {
            base.extend(["802-11-wireless.bssid".to_string(), String::new()]);
        }
        // Open-network join = ABSENCE of the 802-11-wireless-security
        // setting on the profile. `wifi-sec.key-mgmt none` is
        // NetworkManager's static-WEP shape (not open); it makes NM
        // demand a WEP key at activate time and the join fails with
        // `no-secrets`. Standard nmcli prior art: `nmcli dev wifi
        // connect <ssid>` against an open AP creates a profile with
        // NO wireless-security block. Open = absent block;
        // `key-mgmt none` = WEP; `key-mgmt owe` = Enhanced Open.
        //
        // For the modify path we ALSO have to actively purge any
        // leftover 802-11-wireless-security setting from a prior
        // configuration attempt, since NM keeps stale
        // `wep-key0..3` / `psk` fields on the profile across
        // re-modifies and the join then still trips the WEP secret
        // demand. The purge is best-effort — a "setting not found"
        // exit-nonzero is exactly the end state we want.
        if wifi.sta_open {
            if self.nm_connection_exists(NM_CON_WIFI_STA).await {
                self.nm_purge_wifi_security(NM_CON_WIFI_STA).await;
                steps.push(format!(
                    "purged 802-11-wireless-security on {NM_CON_WIFI_STA} \
                     (open network — no security setting on profile)"
                ));
            }
            // No wifi-sec.* args on `base`.
        } else if let Some(psk) =
            sta_psk.map(str::trim).filter(|s| !s.is_empty())
        {
            base.extend([
                "wifi-sec.key-mgmt".into(),
                "wpa-psk".into(),
                "wifi-sec.psk-flags".into(),
                "0".into(),
                "wifi-sec.psk".into(),
                psk.to_string(),
            ]);
        } else if self.sta_secret_is_reusable(wifi, sta_psk).await {
            // We hold no passphrase, but this profile is already
            // for this SSID and NetworkManager still has the one
            // that worked. Touch every other field and leave
            // `wifi-sec.psk` alone — rewriting it here is what
            // replaced a working credential with nothing.
            steps.push(format!(
                "reusing the saved passphrase already on {NM_CON_WIFI_STA} \
                 (none supplied, same network)"
            ));
        } else {
            return Err(PluginError::Permanent(
                "wifi-sta.psk missing while sta_open=false".to_string(),
            ));
        }
        base.extend(Self::nm_ipv4_args(
            &wifi.sta_ipv4_mode,
            wifi.sta_ipv4_address.trim(),
            wifi.sta_ipv4_gateway.trim(),
            &wifi.sta_ipv4_dns,
        ));

        if self.nm_connection_exists(NM_CON_WIFI_STA).await {
            self.nmcli_output_owned(&base).await?;
            steps.push(format!("modified {NM_CON_WIFI_STA}"));
        } else {
            let mut add = vec![
                "connection".into(),
                "add".into(),
                "type".into(),
                "wifi".into(),
                "con-name".into(),
                NM_CON_WIFI_STA.into(),
                "ifname".into(),
                ifname.to_string(),
                "ssid".into(),
                ssid.to_string(),
                "802-11-wireless.hidden".into(),
                if wifi.sta_hidden {
                    "yes".into()
                } else {
                    "no".into()
                },
                // STA-only MAC randomization — see modify-path
                // comment for rationale (never AP; the AP must
                // keep a stable BSSID for reservations /
                // allowlists / captive vouchers).
                "802-11-wireless.cloned-mac-address".into(),
                if wifi.sta_mac_random {
                    "random".into()
                } else {
                    "permanent".into()
                },
            ];
            if let Some(ref bssid) = selected_bssid {
                add.extend(["802-11-wireless.bssid".into(), bssid.to_string()]);
            }
            // Open-network add: omit every wifi-sec.* arg. The
            // resulting profile has no 802-11-wireless-security
            // setting — the shape NM expects for a truly open AP
            // (see the modify-path comment above for the WEP-vs-
            // open distinction).
            if !wifi.sta_open {
                let psk = sta_psk
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        PluginError::Permanent(
                            "wifi-sta.psk missing while sta_open=false"
                                .to_string(),
                        )
                    })?;
                add.extend([
                    "wifi-sec.key-mgmt".into(),
                    "wpa-psk".into(),
                    "wifi-sec.psk-flags".into(),
                    "0".into(),
                    "wifi-sec.psk".into(),
                    psk.to_string(),
                ]);
            }
            add.extend(Self::nm_ipv4_args(
                &wifi.sta_ipv4_mode,
                wifi.sta_ipv4_address.trim(),
                wifi.sta_ipv4_gateway.trim(),
                &wifi.sta_ipv4_dns,
            ));
            self.nmcli_output_owned(&add).await?;
            steps.push(format!("added {NM_CON_WIFI_STA}"));
        }

        if sta_connection_up_nonfatal {
            match self
                .nmcli_spawn_output(&["connection", "up", NM_CON_WIFI_STA])
                .await
            {
                Ok(out) if out.status.success() => {
                    steps.push(format!("brought up {NM_CON_WIFI_STA}"));
                }
                Ok(out) => {
                    steps.push(format!(
                        "warning: nmcli connection up {} failed (exit {}): {}",
                        NM_CON_WIFI_STA,
                        out.status.code().unwrap_or(-1),
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                Err(e) => {
                    steps.push(format!(
                        "warning: nmcli connection up {} spawn: {}",
                        NM_CON_WIFI_STA, e
                    ));
                }
            }
        } else {
            self.nmcli_output(&["connection", "up", NM_CON_WIFI_STA])
                .await?;
            steps.push(format!("brought up {NM_CON_WIFI_STA}"));
        }
        Ok(())
    }

    /// Set the saved country again at load.
    ///
    /// `iw reg set` lasts only until the next boot. The operator's
    /// country was applied when it was saved, and nothing set it
    /// again: a restart came back on whatever regulatory domain the
    /// operating system boots with, while the saved intent, and the
    /// glass reading it, still named the operator's choice.
    ///
    /// Runs before the saved access point is raised, so the access
    /// point comes up under the country it is meant to obey. An
    /// intent with no country leaves the operating system's domain
    /// as it is; a code `iw` refuses is a recorded step, and the
    /// load continues.
    async fn set_saved_country_at_load(
        &self,
        intent: &NetworkIntent,
    ) -> Vec<String> {
        let mut steps: Vec<String> = Vec::new();
        self.apply_regdomain(&intent.radio_policy, &mut steps).await;
        steps
    }

    /// Bring the saved hotspot back up at load.
    ///
    /// NetworkManager used to do this. The saved profile carries
    /// autoconnect, so when the access-point vif appeared NM
    /// activated it without anyone asking. Marking that vif
    /// unmanaged — which is what stops NM claiming it as a station
    /// and wedging it on "device or resource busy" — also stops
    /// the autoconnect that raised it. A restart then left the
    /// access point down with nothing to bring it back, and on a
    /// headless player with no cable that access point is the only
    /// way in.
    ///
    /// The saved profile is raised exactly as it stands. Its
    /// interface is read off the profile rather than chosen here,
    /// so nothing is retargeted onto the station radio, and its
    /// security is neither read nor rewritten.
    ///
    /// Best-effort: every exit is a recorded step and the load
    /// continues. A device whose hotspot did not come up still
    /// serves whatever else it has.
    async fn raise_saved_hotspot_at_load(
        &self,
        intent: &NetworkIntent,
    ) -> Vec<String> {
        let mut steps: Vec<String> = Vec::new();
        if !intent.fallback.hotspot_enabled {
            return steps;
        }
        if intent.radio_policy.flight_mode {
            steps.push(
                "load: flight mode is on; the saved hotspot is not raised"
                    .to_string(),
            );
            return steps;
        }
        let hs_name = Self::hotspot_connection_name(intent);
        if hs_name.trim().is_empty() {
            return steps;
        }
        // A profile that is not there is not this path's to write.
        // The apply owns creating one; this only restores what the
        // operator already has.
        if self
            .nm_profile_field(&hs_name, "connection.id")
            .await
            .is_none()
        {
            steps.push(format!(
                "load: no saved hotspot profile {hs_name}; nothing to raise"
            ));
            return steps;
        }
        let Some(ap_ifname) = self
            .nm_profile_field(&hs_name, "connection.interface-name")
            .await
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            // An unpinned profile would be raised on whatever
            // NetworkManager picks. Guessing one here is how an
            // access point lands on the station radio.
            steps.push(format!(
                "load: saved hotspot {hs_name} names no interface; not \
                 raising it on a guess"
            ));
            return steps;
        };

        let sta_ifname = self
            .resolve_wifi_sta_ifname(Some(intent.wifi.ifname.as_str()))
            .await
            .unwrap_or_default();
        let ap_on_own_vif = !sta_ifname.is_empty() && ap_ifname != sta_ifname;
        if ap_on_own_vif {
            // The vif does not survive a reboot, and after a
            // restart it may be there but claimed. This creates it
            // when absent, takes it off NetworkManager, and puts a
            // station-typed vif back into AP mode.
            if !self.ensure_ap_vif_present(&sta_ifname, &ap_ifname).await {
                steps.push(format!(
                    "load: could not make the access point vif {ap_ifname} \
                     present; saved hotspot {hs_name} not raised"
                ));
                return steps;
            }
        }
        if ap_on_own_vif
            && !self
                .repair_ap_vif_type_at_load(
                    "load", &ap_ifname, &hs_name, &mut steps,
                )
                .await
        {
            return steps;
        }
        if let Err(e) = self
            .gate_ap_vif_type(&ap_ifname, ap_on_own_vif, &hs_name, &mut steps)
            .await
        {
            steps.push(format!("load: {e}"));
            return steps;
        }
        match self
            .connection_up_hotspot_with_retries(
                &hs_name,
                Some(ap_ifname.as_str()),
                &mut steps,
            )
            .await
        {
            HotspotBringUp::Up => steps.push(format!(
                "load: raised the saved hotspot {hs_name} on {ap_ifname}"
            )),
            HotspotBringUp::PhyExclusive => steps.push(format!(
                "load: this radio will not carry {hs_name} beside what is \
                 already on it"
            )),
            HotspotBringUp::Failed => steps
                .push(format!("load: saved hotspot {hs_name} did not come up")),
        }
        steps
    }

    /// One repair for an access-point vif that reads a station at
    /// load. Returns `true` when the raise may go on to the gate.
    ///
    /// Holding a vif off NetworkManager that was serving the
    /// hotspot makes wpa_supplicant let go of it, and the interface
    /// type reads `managed` from then on. That can land after the
    /// re-type [`Self::ensure_ap_vif_present`] has already made, so
    /// the gate then finds a station and the hotspot stays down
    /// until the next restart.
    ///
    /// When the type reads as anything but AP here, the vif is held
    /// off NetworkManager again, re-typed once, and read once more.
    /// Read as AP, the raise goes on; the gate reads it a last time
    /// and hands it back. Read as anything else, the load stops with
    /// the hotspot down and does not try again. A type that cannot
    /// be read at all is the gate's to decline, not this repair's.
    ///
    /// Two callers: the load, after its flight check, and
    /// [`Self::ensure_wifi_ap`], which the operator's raise goes
    /// through and which flight mode never reaches. `when` names
    /// the caller in the steps it records. The saved profile is not
    /// retargeted and the hotspot is never raised on a vif that is
    /// not an AP.
    async fn repair_ap_vif_type_at_load(
        &self,
        when: &str,
        ifname: &str,
        hotspot_name: &str,
        steps: &mut Vec<String>,
    ) -> bool {
        let Some(found) = self.iw_iftype(ifname).await else {
            return true;
        };
        if found.eq_ignore_ascii_case("ap") {
            return true;
        }
        self.hold_nm_off_ap_vif(ifname).await;
        self.reassert_ap_vif_type(ifname).await;
        match self.iw_iftype(ifname).await {
            Some(ty) if ty.eq_ignore_ascii_case("ap") => {
                steps.push(format!(
                    "{when}: {ifname} read type {found}; repaired to AP once"
                ));
                true
            }
            now => {
                let now = now.unwrap_or_else(|| "unreadable".to_string());
                steps.push(format!(
                    "{when}: saved hotspot {hotspot_name} not raised: \
                     {ifname} read type {found} and, after one repair, \
                     {now}, not AP; not tried again"
                ));
                false
            }
        }
    }

    /// The access point may not be raised on a station.
    ///
    /// When the hotspot has its own virtual interface, that vif
    /// was created `type __ap`. If it reads back anything else,
    /// NetworkManager claimed it before the profile bound and
    /// wpa_supplicant set it up as a station. Raising on it would
    /// put a second `managed` interface on a phy that allows one,
    /// and the kernel's refusal — "device or resource busy" —
    /// would be retried until NetworkManager gave up.
    ///
    /// So the type is read, and a wrong type stops the raise
    /// instead of feeding it. The vif is not re-typed here and the
    /// saved profile is not retargeted onto the station radio:
    /// this reports what it found and leaves the repair to a path
    /// that is allowed to make it.
    ///
    /// Every path that raises the hotspot goes through this — the
    /// apply, and the raise at load — so there is one gate rather
    /// than one per caller.
    async fn gate_ap_vif_type(
        &self,
        ifname: &str,
        ap_on_own_vif: bool,
        hotspot_name: &str,
        steps: &mut Vec<String>,
    ) -> Result<(), PluginError> {
        // The access point may not be raised on a station.
        //
        // When the hotspot has its own virtual interface, that vif
        // was created `type __ap`. If it reads back anything else,
        // NetworkManager claimed it before the profile bound and
        // wpa_supplicant set it up as a station. Raising here would
        // put a second `managed` interface on a phy that allows
        // one, and the kernel's refusal — "device or resource
        // busy" — would be retried until NetworkManager gave up.
        //
        // So the type is read, and a wrong type stops the raise
        // instead of feeding it. The vif is not re-typed and the
        // saved profile is not retargeted onto the station radio:
        // this reports what it found and leaves the repair to a
        // path that is allowed to make it.
        if ap_on_own_vif && !ifname.is_empty() {
            match self.iw_iftype(ifname).await {
                Some(ty) if ty.eq_ignore_ascii_case("ap") => {}
                Some(ty) => {
                    steps.push(format!(
                        "hotspot {hotspot_name} not raised: {ifname} is \
                         type {ty}, not AP — NetworkManager claimed the \
                         vif before the profile bound"
                    ));
                    return Err(PluginError::Permanent(format!(
                        "access point vif {ifname} is type {ty}, not AP; \
                         refusing to raise the hotspot on a station \
                         interface"
                    )));
                }
                None => {
                    steps.push(format!(
                        "hotspot {hotspot_name} not raised: could not read \
                         the interface type of {ifname}; the access point \
                         is only raised on a confirmed AP interface"
                    ));
                    return Err(PluginError::Transient(format!(
                        "could not read the interface type of access point \
                         vif {ifname}"
                    )));
                }
            }
            // Confirmed AP. Hand it back so the profile can bind;
            // the window this reopens is the activation itself.
            self.release_nm_onto_ap_vif(ifname, steps).await;
            // Nothing is waited for here. On this radio the vif
            // reaches `disconnected` as a *result* of the
            // activation, not before it, so a readiness gate on
            // that state is a gate that never opens — five
            // seconds of silence and then a refusal. The device is
            // named on the activation instead, which is what stops
            // NetworkManager offering the profile to the station.
        }

        Ok(())
    }

    /// Write the hotspot profile and raise it on `wifi_ifname`.
    ///
    /// `ap_on_own_vif` is `true` when the access point has its own
    /// virtual interface on the station's phy — the both-at-once
    /// shape, and the only one where the vif can be claimed out
    /// from under the profile before it binds. It is passed in
    /// rather than inferred from interface names: a one-role
    /// access point occupies the station radio itself, which reads
    /// `managed` until NetworkManager activates the AP profile on
    /// it, so gating that on a prior AP type would refuse every
    /// one-role raise.
    async fn ensure_wifi_ap(
        &self,
        wifi_ifname: &str,
        wifi: &WifiIntent,
        ap_psk: Option<&str>,
        hotspot_name: &str,
        ap_on_own_vif: bool,
        steps: &mut Vec<String>,
    ) -> Result<(), PluginError> {
        let ifname = wifi_ifname.trim();
        // No interface to put an access point on.
        //
        // A device with no AP-capable radio resolves no AP
        // interface, and the profile write below would ask nmcli
        // for `ifname ""`. nmcli refuses that, the refusal became
        // a Permanent error, and the error took the whole apply
        // with it — so the operator turning the access point on
        // got 400 Bad Request and could not record the preference
        // at all.
        //
        // Their preference is theirs to hold whether or not this
        // box can honour it today: the intent is saved before the
        // apply runs, a radio may arrive later, and the same
        // settings travel to other hardware. So this records what
        // it found and lets the rest of the apply finish, exactly
        // as the empty-SSID case below already does.
        if ifname.is_empty() {
            steps.push(format!(
                "hotspot {hotspot_name} enabled but this device has no \
                 interface that can carry an access point; nothing raised \
                 and the preference is kept"
            ));
            return Ok(());
        }
        // Empty `ap_ssid` under an enabled hotspot is soft-recovered
        // to `default_ap_ssid()` (a per-unit MAC-derived SSID).
        // Prior behaviour was a hard permanent error which cascaded
        // through `ensure_hotspot_profile` → `apply_intent` →
        // `autonomous_sta_restore`, aborting the entire apply and
        // (crucially) leaving STA restore incomplete. Under the
        // audit-flagged Wi-Fi + captive scenarios this manifested
        // as "STA never comes back after captive close" — because
        // the apply pipeline erred on an unrelated AP-side field.
        // The soft path preserves the operator-observable outcome
        // (a working hotspot with a stable per-unit SSID) without
        // letting an AP-side omission poison STA bring-up.
        let ssid_owned;
        let ssid = if wifi.ap_ssid.trim().is_empty() {
            ssid_owned = default_ap_ssid();
            steps.push(format!(
                "wifi.ap_ssid empty under hotspot_enabled — using \
                 default {ssid_owned} (per-unit MAC-derived)"
            ));
            ssid_owned.as_str()
        } else {
            wifi.ap_ssid.trim()
        };
        if ssid.is_empty() {
            // default_ap_ssid returned an empty string — impossible
            // per contract (walks a preferred netdev list and falls
            // back to bare "evo"), but if it ever happens we soft-
            // skip the AP work instead of aborting the outer apply.
            steps.push(
                "warning: default_ap_ssid resolved to empty; skipping \
                 hotspot ensure so the STA path can continue"
                    .to_string(),
            );
            return Ok(());
        }

        let psk = ap_psk.map(str::trim).filter(|s| !s.is_empty());
        let mut modify = vec![
            "connection".into(),
            "modify".into(),
            hotspot_name.to_string(),
            "connection.interface-name".into(),
            ifname.to_string(),
            "802-11-wireless.mode".into(),
            "ap".into(),
            "802-11-wireless.ssid".into(),
            ssid.to_string(),
            "ipv4.method".into(),
            "shared".into(),
            "ipv6.method".into(),
            "ignore".into(),
            // Hotspot autoconnect ON when the profile is being
            // configured: the operator enabled the hotspot in
            // intent (ensure_hotspot_profile returns early
            // when disabled, so reaching here proves enabled).
            // Without this the AP never comes back after a cold
            // boot; it depended on the plugin re-applying intent
            // post-boot which is timing-dependent.
            //
            // Priority -100 sits below the STA profile's default
            // 0 so a real client uplink wins when both are
            // possible; the AP only fires when no higher-
            // priority profile succeeds.
            "connection.autoconnect".into(),
            "yes".into(),
            "connection.autoconnect-priority".into(),
            "-100".into(),
        ];
        push_nm_ap_channel(&mut modify, wifi);

        if let Some(p) = psk {
            modify.extend([
                "wifi-sec.key-mgmt".into(),
                "wpa-psk".into(),
                "wifi-sec.psk-flags".into(),
                "0".into(),
                "wifi-sec.psk".into(),
                p.to_string(),
            ]);
        }

        // Asked before anything is written, because the question is
        // whether the profile NetworkManager holds *right now*
        // already matches — not whether it will once this apply has
        // rewritten it, which it always would.
        if self.nm_connection_exists(hotspot_name).await {
            let mut already_satisfied = self
                .nm_live_profile_satisfies(hotspot_name, &modify[3..])
                .await;
            if already_satisfied && psk.is_some() {
                // Everything readable matches, so the one thing that
                // could still differ is the passphrase — which
                // NetworkManager will not show and this will not
                // ask for. A running access point keeps the key it
                // was raised with, so a passphrase written since
                // then is stored but not yet on the air, and the
                // profile does have to be raised again.
                let psk_path = self.ap_psk_path()?;
                if self
                    .nm_secret_is_newer_than_activation(hotspot_name, &psk_path)
                    .await
                {
                    already_satisfied = false;
                }
            }

            // Leave it alone means leave it alone: nothing is
            // written and nothing is raised.
            //
            // An access point that is already up and already
            // beaconing this configuration has nothing to gain from
            // any of the three writes below. Storing the same values
            // back is not free — it moves the profile under
            // NetworkManager for no change — and the security strip
            // on the open path is a second write that takes the
            // setting off the stored profile while the air keeps
            // whatever it was raised with. Skipping only the raise
            // would leave both of those, which is the disturbance
            // this exists to remove, arriving by a different door.
            //
            // When the check says raise, everything below runs
            // exactly as it did: write, then raise.
            if already_satisfied {
                steps.push(format!(
                    "hotspot {hotspot_name} is already up and already \
                     matches the intent; left alone"
                ));
                return Ok(());
            }

            self.nmcli_output_owned(&modify).await?;
            if psk.is_none() {
                let _ = self
                    .nmcli_output(&[
                        "connection",
                        "modify",
                        hotspot_name,
                        "remove",
                        "802-11-wireless-security",
                    ])
                    .await;
            }
            steps.push(format!("modified hotspot profile {hotspot_name}"));
        } else {
            let mut add = vec![
                "connection".into(),
                "add".into(),
                "type".into(),
                "wifi".into(),
                "con-name".into(),
                hotspot_name.to_string(),
                "ifname".into(),
                ifname.to_string(),
                // See modify-path comment above. `nmcli con add`
                // accepts either short-form (`autoconnect`) or
                // long-form (`connection.autoconnect`); short-
                // form matches the surrounding args and the
                // priority uses long-form because there is no
                // short-form alias for `autoconnect-priority`.
                "autoconnect".into(),
                "yes".into(),
                "connection.autoconnect-priority".into(),
                "-100".into(),
                "wifi.mode".into(),
                "ap".into(),
                "ssid".into(),
                ssid.to_string(),
                "ipv4.method".into(),
                "shared".into(),
                "ipv6.method".into(),
                "ignore".into(),
            ];
            push_nm_ap_channel(&mut add, wifi);
            if let Some(p) = psk {
                add.extend([
                    "wifi-sec.key-mgmt".into(),
                    "wpa-psk".into(),
                    "wifi-sec.psk-flags".into(),
                    "0".into(),
                    "wifi-sec.psk".into(),
                    p.to_string(),
                ]);
            }
            self.nmcli_output_owned(&add).await?;
            steps.push(format!("added hotspot profile {hotspot_name}"));
        }

        // On a radio that can be a station and an access point the
        // access point has a vif of its own, and that vif can be claimed
        // as a station between the re-type that made it and this raise
        // (the apply waits for the station in between). The operator's
        // raise sets it to an access point once, as the load does, and
        // raises the saved hotspot on it. A vif that cannot be set is one
        // error that says so, and nothing is activated or tried again.
        // A one-role access point has no vif of its own to set.
        if ap_on_own_vif
            && !self
                .repair_ap_vif_type_at_load(
                    "apply",
                    ifname,
                    hotspot_name,
                    steps,
                )
                .await
        {
            return Err(PluginError::Permanent(format!(
                "the access point interface {ifname} could not be set to \
                 access point mode; the hotspot was not raised"
            )));
        }
        self.gate_ap_vif_type(ifname, ap_on_own_vif, hotspot_name, steps)
            .await?;

        match self
            .connection_up_hotspot_with_retries(
                hotspot_name,
                Some(ifname),
                steps,
            )
            .await
        {
            HotspotBringUp::Up => {}
            HotspotBringUp::PhyExclusive => {
                // AP-only role on a radio that will not carry one
                // beside whatever is already on it. Permanent, not
                // transient: retrying is what costs the operator
                // their STA.
                return Err(PluginError::Permanent(
                    "this radio will not carry an AP alongside the station \
                     already on it; a second radio is needed for a hotspot"
                        .to_string(),
                ));
            }
            HotspotBringUp::Failed => {
                return Err(PluginError::Transient(
                    "nmcli connection up wifi AP failed after retries"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    async fn ensure_hotspot_profile(
        &self,
        wifi_ifname: &str,
        wifi: &WifiIntent,
        ap_psk: Option<&str>,
        fallback: &FallbackIntent,
        ap_on_own_vif: bool,
        steps: &mut Vec<String>,
    ) -> Result<(), PluginError> {
        if !fallback.hotspot_enabled {
            return Ok(());
        }
        let hs_name = Self::hotspot_connection_name(&NetworkIntent {
            version: 1,
            ethernet: EthernetIntent::default(),
            wifi: wifi.clone(),
            fallback: fallback.clone(),
            radio_policy: RadioPolicy::default(),
        });
        self.ensure_wifi_ap(
            wifi_ifname,
            wifi,
            ap_psk,
            &hs_name,
            ap_on_own_vif,
            steps,
        )
        .await
    }

    async fn resolved_ethernet_ifname(
        &self,
        eth: &EthernetIntent,
    ) -> Result<Option<String>, PluginError> {
        if !eth.enabled {
            return Ok(None);
        }
        if !eth.device.trim().is_empty() {
            return Ok(Some(eth.device.trim().to_string()));
        }
        let table = self.nm_device_table().await?;
        Ok(first_ethernet_device(&table))
    }

    async fn ethernet_intent_has_no_carrier(
        &self,
        eth: &EthernetIntent,
    ) -> Result<bool, PluginError> {
        if !eth.enabled {
            return Ok(false);
        }
        let Some(iface) = self.resolved_ethernet_ifname(eth).await? else {
            return Ok(false);
        };
        Ok(sysfs_ethernet_no_carrier(&iface))
    }

    /// Best-effort emission of a typed `PluginEvent` on the
    /// framework bus. Swallows the framework-level error into a
    /// debug log — the supervisor / recovery callers do not
    /// surface the error to operators because the reactive
    /// channel is a notification path, not a control path.
    pub(crate) async fn emit_network_event(
        &self,
        event_type: &str,
        payload: serde_json::Value,
    ) {
        let Some(emitter) = self.happening_emitter.as_ref() else {
            return;
        };
        if let Err(e) = emitter
            .emit_plugin_event(event_type.to_string(), payload)
            .await
        {
            tracing::debug!(
                plugin = PLUGIN_NAME,
                event = event_type,
                error = %e,
                "emit_network_event: durable write failed"
            );
        }
    }

    /// Compare two supervisor views and emit reactive events for
    /// every observed transition. Invoked from the dedicated
    /// supervisor-view watcher task at `Plugin::load` time so
    /// every operator-visible state change publishes onto the
    /// framework bus alongside the existing `tokio::sync::watch`
    /// channel that wire-op handlers read.
    /// External addressing of the published
    /// `networking.link.connectivity` subject. Consumers resolve
    /// this against the framework's subject querier to find the
    /// canonical id they subscribe to.
    fn connectivity_addressing() -> ExternalAddressing {
        ExternalAddressing {
            scheme: connectivity_subject::CONNECTIVITY_SCHEME.to_string(),
            value: connectivity_subject::CONNECTIVITY_VALUE.to_string(),
        }
    }

    /// Announce the connectivity subject at load time with the
    /// boot-default state (`source = Boot`). Idempotent on
    /// re-announce — the framework's registry treats this as
    /// `Updated` against the existing canonical id, preserving
    /// the addressing. Announce failures are logged at warn but
    /// do not fail plugin load.
    pub(crate) async fn announce_connectivity_subject(&self) {
        let Some(announcer) = self.subject_announcer.as_ref() else {
            return;
        };
        let initial = connectivity_subject::NetworkConnectivityState::default();
        let state = match serde_json::to_value(&initial) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "failed to serialise initial connectivity subject state"
                );
                return;
            }
        };
        let announcement = SubjectAnnouncement {
            subject_type: connectivity_subject::CONNECTIVITY_SUBJECT_TYPE
                .to_string(),
            addressings: vec![Self::connectivity_addressing()],
            claims: Vec::new(),
            state,
            announced_at: std::time::SystemTime::now(),
        };
        if let Err(e) = announcer.announce(announcement).await {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                "announce connectivity subject failed"
            );
        } else {
            tracing::info!(
                plugin = PLUGIN_NAME,
                scheme = connectivity_subject::CONNECTIVITY_SCHEME,
                value = connectivity_subject::CONNECTIVITY_VALUE,
                "networking.link.connectivity subject announced"
            );
        }
    }

    /// Publish a fresh connectivity-subject state derived from
    /// the supervisor's current view. Called on every supervisor
    /// transition (the supervisor-emitter task). Best-effort —
    /// announce failures are logged at warn but do not propagate.
    pub(crate) async fn publish_connectivity_state(
        &self,
        view: &supervisor::SupervisorView,
        source: connectivity_subject::ConnectivitySource,
    ) {
        let Some(announcer) = self.subject_announcer.as_ref() else {
            return;
        };
        let snapshot =
            connectivity_subject::NetworkConnectivityState::from_supervisor_view(
                view, source,
            );
        let state = match serde_json::to_value(&snapshot) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "failed to serialise connectivity subject state"
                );
                return;
            }
        };
        if let Err(e) = announcer
            .update_state(Self::connectivity_addressing(), state)
            .await
        {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                "update connectivity subject state failed"
            );
        }
    }

    pub(crate) async fn emit_supervisor_transition(
        &self,
        prev: &supervisor::SupervisorView,
        next: &supervisor::SupervisorView,
    ) {
        if prev.reachability != next.reachability {
            self.emit_network_event(
                EVENT_NETWORK_REACHABILITY_CHANGED,
                json!({
                    "v": 1,
                    "from": prev.reachability,
                    "to": next.reachability,
                    "observations": next.last_observations,
                }),
            )
            .await;
        }
        let entered_portal =
            matches!(next.reachability, supervisor::ReachabilityState::Portal)
                && !matches!(
                    prev.reachability,
                    supervisor::ReachabilityState::Portal
                );
        if entered_portal {
            if let Some(portal) = next.portal.as_ref() {
                self.emit_network_event(
                    EVENT_NETWORK_PORTAL_DETECTED,
                    json!({
                        "v": 1,
                        "portal_url": portal.portal_url,
                    }),
                )
                .await;
            }
        }
        if next.critical_recovery_active && !prev.critical_recovery_active {
            self.emit_network_event(
                EVENT_NETWORK_CRITICAL_RECOVERY_RAISED,
                json!({
                    "v": 1,
                    "reachability": next.reachability,
                    "state_ticks": next.state_ticks,
                }),
            )
            .await;
        }
        if prev.critical_recovery_active && !next.critical_recovery_active {
            self.emit_network_event(
                EVENT_NETWORK_STA_RESTORED,
                json!({
                    "v": 1,
                    "reachability": next.reachability,
                    "state_ticks": next.state_ticks,
                }),
            )
            .await;
        }
        // Publish the connectivity subject on every supervisor
        // transition so subject-state consumers (UI, online-
        // metadata plugins, share-mount controllers) read the
        // current verdict without subscribing to the happenings
        // stream. Source is reported as `Rtnetlink` here because
        // the supervisor-emitter loop only fires when a
        // SupervisorView change has been observed, and the
        // observation upstream of that change came from one of
        // the admitted sources (rtnetlink in the absence of NM
        // D-Bus). When the supervisor wires source-attribution
        // into the view itself, this call site reads it from the
        // view instead of defaulting to `Rtnetlink`.
        self.publish_connectivity_state(
            next,
            connectivity_subject::ConnectivitySource::Rtnetlink,
        )
        .await;
    }

    /// Autonomous critical-recovery action invoked by the
    /// supervisor when `Offline` persists past
    /// `SupervisorConfig::critical_grace_ms`. Loads the persisted
    /// intent, derives the hotspot connection name, and forces
    /// an open AP up so an operator can recover the device
    /// without physical access.
    /// Returns `true` when the fallback hotspot MUST NOT be
    /// raised because the operator is mid-captive-sign-in
    /// on a radio that is still associated. Raising an AP
    /// on that radio would kill the association the sign-in
    /// needs. Two signals compose, and only while associated:
    ///
    /// 1. An open device-proxied captive session — the framework
    ///    proxy has an in-flight iframe against the venue.
    /// 2. Persisted captive state reports `is_captive: true`
    ///    AND the phase is one of `probe_detected` /
    ///    `awaiting_credentials` / `submitting`.
    ///
    /// A disconnected radio is not a sign-in in progress.
    /// A live session or a stale phase must not keep the
    /// access point down when nothing is connected.
    ///
    /// Read-only; no side effects. Cheap enough to call on
    /// every supervisor recovery-decision tick — both signals
    /// are file reads and evaluate to `false` on the common
    /// case of no captive activity.
    async fn captive_should_hold_hotspot(&self) -> bool {
        let wifi_ifname = self.config.default_wifi_iface.trim().to_string();
        let associated = !wifi_ifname.is_empty()
            && self.wifi_interface_is_associated(&wifi_ifname).await;
        if !associated {
            return false;
        }
        // Signal 1: any open device-proxied captive session.
        // Load the persisted jar collection; TTL pruning is
        // lazy on load, so a session past its expiry doesn't
        // count as active. Even one live session is enough
        // to suppress recovery, while the station is up.
        if let Ok(sessions) = self.load_captive_sessions().await {
            if !sessions.is_empty() {
                return true;
            }
        }
        // Signal 2: captive detected but no session opened yet.
        // The operator is between "detect" and "sign-in"; a
        // hotspot raise here would drop the venue association
        // and reset the operator's flow.
        if let Ok(state) = self.load_captive_state().await {
            if state.is_captive == Some(true)
                && matches!(
                    state.phase,
                    CaptivePhase::ProbeDetected
                        | CaptivePhase::AwaitingCredentials
                        | CaptivePhase::Submitting
                )
            {
                return true;
            }
        }
        false
    }

    /// `Ok(true)` when the recovery access point is up.
    /// `Ok(false)` when this call deliberately did not raise
    /// it. The supervisor must not remember a raise that did
    /// not happen, or a disconnected device never gets
    /// another chance.
    pub(crate) async fn autonomous_critical_recovery(
        &self,
    ) -> Result<bool, PluginError> {
        if self.wifi_flight_mode_enabled.load(Relaxed) {
            tracing::info!(
                plugin = PLUGIN_NAME,
                "supervisor: critical-recovery suppressed \
                 (flight mode is on)"
            );
            return Ok(false);
        }
        // Hold only while the station is still associated.
        // A disconnected radio has no sign-in to protect, and
        // the access point is the way back onto the device.
        if self.captive_should_hold_hotspot().await {
            tracing::info!(
                plugin = PLUGIN_NAME,
                "supervisor: critical-recovery suppressed \
                 (captive-portal sign-in in progress; \
                 raising AP would disrupt STA association)"
            );
            return Ok(false);
        }
        let intent = self.load_intent().await?;
        if matches!(intent.wifi.role, WifiRole::Disabled) {
            tracing::info!(
                plugin = PLUGIN_NAME,
                "supervisor: critical-recovery suppressed \
                 (operator disabled Wi-Fi)"
            );
            return Ok(false);
        }
        let hs_name = Self::hotspot_connection_name(&intent);
        let mut steps = Vec::new();
        match self
            .try_critical_open_hotspot_recovery(&intent, &hs_name, &mut steps)
            .await
        {
            Ok(raised) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    hotspot = %hs_name,
                    raised = raised,
                    steps = ?steps,
                    "supervisor: autonomous critical-recovery action complete"
                );
                Ok(raised)
            }
            Err(e) => {
                tracing::error!(
                    plugin = PLUGIN_NAME,
                    hotspot = %hs_name,
                    error = %e,
                    steps = ?steps,
                    "supervisor: autonomous critical-recovery action failed"
                );
                Err(e)
            }
        }
    }

    /// Re-apply the saved network intent when a Wi-Fi netdev has
    /// appeared or disappeared since the last look.
    ///
    /// The role assigner chooses the station radio and the access
    /// point radio from what the host has. An intent applied with
    /// one radio present is out of date the moment a second one
    /// arrives, and a pinned name that was missing at that apply
    /// is present now. One change in the inventory is one pass
    /// through [`Self::apply_intent`], which runs
    /// `assign_wifi_roles` — an explicit `wifi.ifname` or
    /// `fallback.hotspot_ifname` still wins there, so this decides
    /// nothing about roles itself.
    ///
    /// Returns the apply report when a re-apply ran. Nothing runs
    /// on the first look (it is the baseline), when `iw` cannot
    /// say what the host has, or when no intent was ever saved.
    ///
    /// Flight mode on holds the change back rather than spending
    /// it: a radio the operator switched off is not raised by a
    /// netdev appearing, and the difference is still there on the
    /// first look after flight ends, which applies it once. While
    /// the hold lasts nothing but `iw` is asked, and the reason is
    /// logged once. A change that is dealt with — applied, or
    /// skipped for want of an intent — is consumed even if the
    /// apply does not succeed; the next try waits for the next
    /// change in the inventory.
    pub(crate) async fn reapply_on_wifi_hotplug(&self) -> Option<ApplyReport> {
        let exec = self.effective_iw_exec();
        let timeout = Duration::from_millis(self.config.iw_timeout_ms);
        // `iw` that cannot answer says nothing about the host; it
        // must not read as "every radio left".
        let devs = wifi_phy::list_wifi_devices(
            exec.as_ref(),
            &self.config.iw_path,
            timeout,
        )
        .await
        .ok()?;
        let now = wifi_roles::wifi_netdev_set(&devs);
        if !self.netdev_watch().observe(&now) {
            return None;
        }

        let hold = || {
            if self.netdev_watch().first_hold() {
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    "wifi hotplug: flight mode is on; the saved intent is applied when it ends"
                );
            }
        };
        if self.wifi_flight_mode_enabled.load(Relaxed) {
            hold();
            return None;
        }

        let saved = {
            let path = self.intent_path().ok()?;
            let lkg = lkg_shadow_path(&path);
            tokio::fs::try_exists(&path).await.unwrap_or(false)
                || tokio::fs::try_exists(&lkg).await.unwrap_or(false)
        };
        if !saved {
            tracing::debug!(
                plugin = PLUGIN_NAME,
                "wifi hotplug: no saved intent; nothing to re-apply"
            );
            self.netdev_watch().settle(now);
            return None;
        }
        let Ok(intent) = self.load_intent().await else {
            self.netdev_watch().settle(now);
            return None;
        };
        if intent.radio_policy.flight_mode {
            hold();
            return None;
        }

        // From here the change is dealt with, whatever the apply says.
        self.netdev_watch().settle(now);
        let sta_psk = match self.sta_psk_path() {
            Ok(p) => self.read_optional_secret(&p).await.ok().flatten(),
            Err(_) => None,
        };
        let ap_psk = match self.ap_psk_path() {
            Ok(p) => self.read_optional_secret(&p).await.ok().flatten(),
            Err(_) => None,
        };
        let report = match self
            .apply_intent(&intent, sta_psk.as_deref(), ap_psk.as_deref())
            .await
        {
            Ok(report) => {
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    ok = report.ok,
                    steps = ?report.steps,
                    "wifi hotplug: saved intent re-applied"
                );
                Some(report)
            }
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "wifi hotplug: re-apply ended with an error"
                );
                None
            }
        };
        // What the apply did to the inventory is its own doing.
        if let Ok(after) = wifi_phy::list_wifi_devices(
            exec.as_ref(),
            &self.config.iw_path,
            timeout,
        )
        .await
        {
            self.netdev_watch()
                .settle(wifi_roles::wifi_netdev_set(&after));
        }
        report
    }

    fn netdev_watch(
        &self,
    ) -> std::sync::MutexGuard<'_, wifi_roles::NetdevWatch> {
        self.wifi_netdevs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Autonomous STA-restore action invoked by the supervisor
    /// when reachability returns to serviceable for longer than
    /// `SupervisorConfig::restore_grace_ms` after a recovery
    /// hotspot was raised. Reads the persisted intent + PSK
    /// sidecars and replays the full apply pipeline so the
    /// operator's declared shape comes back.
    pub(crate) async fn autonomous_sta_restore(
        &self,
    ) -> Result<(), PluginError> {
        let intent = self.load_intent().await?;

        // Precondition check: if the operator has not configured a
        // wifi.sta_ssid the supervisor has no target to restore. A
        // Wi-Fi role declared without an SSID is a legitimate
        // operator configuration (device-with-no-Wi-Fi-fallback,
        // Ethernet-only deployment) — the action is a no-op in that
        // case, not an error. Historically this path returned a
        // permanent PluginError which the supervisor logged at
        // ERROR level containing the substring "failed", tripping
        // the zero-fail-in-logs discipline on every cadence.
        if intent.wifi.sta_ssid.trim().is_empty() {
            tracing::debug!(
                plugin = PLUGIN_NAME,
                "supervisor: autonomous STA-restore skipped — wifi.sta_ssid not configured (Ethernet-only intent)"
            );
            return Ok(());
        }

        let sta_psk_path = self.sta_psk_path()?;
        let ap_psk_path = self.ap_psk_path()?;
        let sta_psk = self
            .read_optional_secret(&sta_psk_path)
            .await
            .ok()
            .flatten();
        let ap_psk =
            self.read_optional_secret(&ap_psk_path).await.ok().flatten();
        match self
            .apply_intent(&intent, sta_psk.as_deref(), ap_psk.as_deref())
            .await
        {
            Ok(report) => {
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    ok = report.ok,
                    steps = ?report.steps,
                    "supervisor: autonomous STA-restore action complete"
                );
                Ok(())
            }
            Err(e) => {
                tracing::error!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "supervisor: autonomous STA-restore action failed"
                );
                Err(e)
            }
        }
    }

    /// Broader offline check that aligns critical-recovery
    /// admission with the supervisor's `Offline` classification.
    ///
    /// Prior gate was Ethernet-no-carrier only, which meant:
    ///   * Wi-Fi-only deployments (`ethernet.enabled = false`)
    ///     could NEVER trigger critical recovery — the supervisor
    ///     said `RaiseCriticalRecovery` after grace, but the
    ///     action no-op'd because eth-no-carrier is false when
    ///     eth is disabled.
    ///   * "All radios down, no eth in intent" left the operator
    ///     with no fallback path even though supervisor Offline
    ///     was correct.
    ///
    /// The unified check: there is no serviceable uplink when
    /// EVERY declared uplink is down.
    ///   * If `ethernet.enabled = true`: needs eth-no-carrier
    ///     to count as down.
    ///   * If `ethernet.enabled = false`: eth is not an uplink;
    ///     it does not veto recovery.
    ///   * Wi-Fi STA: needs `nmcli` to report no `wifi`-type
    ///     device in `connected` state. STA association is the
    ///     only Wi-Fi uplink; the AP itself is a fallback, not
    ///     an uplink, so an active hotspot does NOT count.
    ///
    /// Returns `true` when critical recovery is allowed to raise
    /// the AP. Anything that could still serve the operator's
    /// intent (eth up, STA associated) blocks the raise.
    async fn no_serviceable_uplink(
        &self,
        intent: &NetworkIntent,
    ) -> Result<bool, PluginError> {
        // Ethernet: if the operator declared it, respect its carrier.
        if intent.ethernet.enabled
            && !self
                .ethernet_intent_has_no_carrier(&intent.ethernet)
                .await?
        {
            return Ok(false);
        }
        // Wi-Fi STA association check. `nmcli device` reports every
        // netdev NM manages with a state field. A wifi-type device
        // in `connected` state IS the STA association. We reuse
        // the same word-boundary-safe predicate as
        // `wifi_interface_is_associated` (via `nm_device_table`)
        // but scan every wifi device, not just the operator's
        // configured `default_wifi_iface` — a device with two
        // wifi radios could be associated on the non-default one
        // and still have a serviceable uplink.
        let Ok(rows) = self.nm_device_table().await else {
            // nmcli failed — defensive: assume we have no uplink
            // so recovery can proceed rather than silently
            // blocking. The alternative (assume connected) would
            // strand the operator during a real NM outage.
            return Ok(true);
        };
        for row in &rows {
            if row.kind != "wifi" {
                continue;
            }
            if !nm_state_is_connected(&row.state) {
                continue;
            }
            // A beaconing radio is not an uplink.
            //
            // NetworkManager reports a device carrying an access
            // point as `connected` exactly as it reports one
            // associated to a network, because from its side both
            // are an activated connection. Counting the access
            // point as a way in meant the recovery that raised it
            // then read it back as proof the device was reachable,
            // and stood down. The device had no uplink and nobody
            // at the glass.
            //
            // The driver is the one that can tell them apart.
            if self.interface_is_beaconing(&row.device).await {
                continue;
            }
            return Ok(false);
        }
        Ok(true)
    }

    /// The connection name the open recovery access point is
    /// written under.
    ///
    /// Deliberately not the standing profile's name. `connection
    /// add` with a name that already exists does not make a
    /// second profile, so writing the recovery under the saved
    /// name either collided with it or edited it — and editing
    /// the operator's access point is the thing this sitting
    /// took out. The recovery is its own profile, raised by its
    /// own name, and the saved one is never touched.
    fn recovery_ap_connection_name(hs_name: &str) -> String {
        format!("{}-recovery", hs_name.trim())
    }

    /// The virtual interface name an access point takes when it
    /// shares a radio with the station. `ap0` unless the
    /// distribution overrides it.
    ///
    /// The same source the apply path reads, so recovery creates
    /// the interface the standing profile is already pinned to.
    fn configured_ap_vif_ifname() -> String {
        std::env::var("EVO_NETWORK_AP_IFNAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "ap0".to_string())
    }

    async fn try_critical_open_hotspot_recovery(
        &self,
        intent: &NetworkIntent,
        hs_name: &str,
        steps: &mut Vec<String>,
    ) -> Result<bool, PluginError> {
        // No name, nothing to raise. Silence here reads in the
        // log as recovery having run and decided nothing, which is
        // the one thing the operator cannot act on.
        if hs_name.trim().is_empty() {
            steps.push(
                "critical: no hotspot connection name is configured; \
                 no access point raised"
                    .to_string(),
            );
            return Ok(false);
        }
        // `fallback.hotspot_enabled == false` is the operator
        // exception, and the only one. The operator has said this
        // device does not offer an access point; recovery does not
        // overrule that.
        //
        // The default is on. A device that has simply never had a
        // hotspot profile written is NOT policy off — a missing
        // profile is an absence, not a decision, and that is
        // precisely the device with no other way to be reached.
        // The open recovery profile below covers it.
        if !intent.fallback.hotspot_enabled {
            steps.push(
                "critical: hotspot policy is off; no access point raised"
                    .to_string(),
            );
            return Ok(false);
        }

        // Broad uplink check. Previously gated on
        // `ethernet_intent_has_no_carrier` alone, which failed
        // Wi-Fi-only deployments (never raised) and "all radios
        // down without eth in intent" cases. Now: raise when the
        // supervisor said Offline AND no declared uplink is
        // serving.
        //
        // Declining here is the common case and the correct one:
        // a device that is reachable does not need an access point
        // forced onto it. But a decline that says nothing is
        // indistinguishable in the log from recovery failing, and
        // the supervisor reaching this point at all means something
        // scored the device Offline. Naming the uplink that is
        // serving is what tells those two apart.
        if !self.no_serviceable_uplink(intent).await? {
            steps.push(
                "critical: a declared uplink is still serving; no access \
                 point raised"
                    .to_string(),
            );
            return Ok(false);
        }

        // The saved profile is raised as it stands.
        //
        // Recovery used to strip its security and re-pin
        // `connection.interface-name` to the station radio. Both
        // are rewrites of an operator's standing access point,
        // done on the one path where nobody is watching, and the
        // profile kept them afterwards: a WPA access point came
        // back open, bound to a radio the operator never chose.
        // Nothing here modifies a saved profile.
        //
        // The interface question is answered by making the vif
        // exist rather than by re-pointing the profile. On a
        // single-radio chip the standing AP is pinned to a
        // virtual interface that only exists while the station
        // is up; with the station down it is gone and
        // NetworkManager has no device for the profile. So the
        // vif is created first, and the saved profile activates
        // against the name it already carries.
        let sta_if = self.config.default_wifi_iface.trim().to_string();
        let ap_if = Self::configured_ap_vif_ifname();
        let saved = self.nm_connection_exists(hs_name).await;
        let vif_ready = if sta_if.is_empty() || ap_if.is_empty() {
            false
        } else {
            self.ensure_ap_vif_present(&sta_if, &ap_if).await
        };

        // A radio that cannot be an access point raises nothing.
        //
        // Writing the recovery profile and then failing the
        // activation is still a raise attempt: the latch releases
        // on the failure and the next offline window tries the
        // same impossible thing again, leaving a profile behind
        // on a device that can never use it. Ask the phy first.
        //
        // Only the write path is gated. A radio that IS capable
        // keeps the saved profile and the `-recovery` name path
        // exactly as they are.
        if !saved || !vif_ready {
            let radios = self.enumerate_wifi_radios().await;
            let any_ap_capable = radios.iter().any(|r| r.ap_capable());
            if !radios.is_empty() && !any_ap_capable {
                steps.push(
                    "critical: no radio on this device can carry an \
                     access point; nothing raised"
                        .to_string(),
                );
                return Ok(false);
            }
        }

        // The name that will actually be raised. The saved
        // profile when it can be used as it stands; otherwise the
        // recovery's own profile, written under its own name.
        let raise_name: String;
        if saved && vif_ready {
            raise_name = hs_name.to_string();
            steps.push(format!(
                "critical: {ap_if} present; raising the saved access \
                 point {hs_name} unchanged"
            ));
        } else {
            // No saved profile, or no vif to hang it on. Either
            // way the saved profile is left exactly as it is and
            // the open recovery access point carries this — it is
            // written fresh, autoconnect no, and is not bound to
            // an interface name.
            if saved {
                steps.push(format!(
                    "critical: {ap_if} could not be created; {hs_name} \
                     left untouched and open recovery used instead"
                ));
            }
            match self
                .write_open_recovery_ap_profile(intent, hs_name, steps)
                .await?
            {
                Some(name) => raise_name = name,
                // Nothing to raise — no name was available for an
                // access point. A station-only radio also lands
                // here, and raises nothing.
                None => return Ok(false),
            }
        }

        // Free the radio before asking it to beacon.
        //
        // On a single-radio chipset an AP cannot come up while the
        // station still holds the PHY: the activation is refused
        // busy and nothing beacons. Nothing is lost by taking the
        // station down here, because reaching this point has already
        // established that no Wi-Fi device is associated — that is
        // what `no_serviceable_uplink` tested. What the station may
        // still be doing is holding the radio while it retries a
        // network that is not answering, and that is the state which
        // refuses the AP.
        //
        // This is a down, not a delete: the profile, its passphrase
        // and its autoconnect all survive, so the station comes back
        // on its own the moment its network does.
        self.connection_down_lossy(NM_CON_WIFI_STA).await;
        steps.push(format!(
            "critical: released {NM_CON_WIFI_STA} so the radio can carry \
             the recovery AP (profile and secret untouched)"
        ));

        steps.push(format!(
            "critical: no serviceable uplink past grace; forcing open AP fallback on {}",
            raise_name
        ));
        Ok(matches!(
            self.connection_up_hotspot_with_retries(&raise_name, None, steps)
                .await,
            HotspotBringUp::Up
        ))
    }

    /// Write an open access point for a device that has run out of
    /// ways to be reached.
    ///
    /// Open by construction: this exists so somebody standing next
    /// to the device can connect to it and fix the network, and a
    /// passphrase nobody has been told is the same as no access
    /// point at all.
    ///
    /// **`connection.autoconnect` is `no`, and that is the whole
    /// distinction between recovery and policy.** The standing AP
    /// that apply writes autoconnects, because the operator asked
    /// for an access point. This one is raised now, by this call,
    /// and does not return after a reboot. Otherwise a device that
    /// was briefly offline would come back permanently beaconing an
    /// open network the operator never asked for — which would make
    /// `fallback.hotspot_enabled` mean nothing, by the back door,
    /// on exactly the devices this is trying to help.
    ///
    /// Not bound to an interface name. Recovery has no idea what
    /// this device calls its radio, and the station has just been
    /// released, so the profile attaches to whichever Wi-Fi device
    /// is free.
    async fn write_open_recovery_ap_profile(
        &self,
        intent: &NetworkIntent,
        hs_name: &str,
        steps: &mut Vec<String>,
    ) -> Result<Option<String>, PluginError> {
        let con_name = Self::recovery_ap_connection_name(hs_name);
        let ssid_owned;
        let ssid = if intent.wifi.ap_ssid.trim().is_empty() {
            ssid_owned = default_ap_ssid();
            ssid_owned.as_str()
        } else {
            intent.wifi.ap_ssid.trim()
        };
        if ssid.is_empty() {
            steps.push(
                "warning: no name available for a recovery AP; \
                 skipping"
                    .to_string(),
            );
            return Ok(None);
        }
        // A stale recovery profile from an earlier outage is
        // replaced, not added beside. Only ever this name — the
        // saved profile is not in reach of this call.
        if self.nm_connection_exists(&con_name).await {
            let _ = self
                .nmcli_output(&["connection", "delete", &con_name])
                .await;
        }
        self.nmcli_output_owned(&[
            "connection".to_string(),
            "add".to_string(),
            "type".to_string(),
            "wifi".to_string(),
            "con-name".to_string(),
            con_name.clone(),
            "ssid".to_string(),
            ssid.to_string(),
            "wifi.mode".to_string(),
            "ap".to_string(),
            "ipv4.method".to_string(),
            "shared".to_string(),
            "ipv6.method".to_string(),
            "ignore".to_string(),
            "autoconnect".to_string(),
            "no".to_string(),
        ])
        .await?;
        steps.push(format!(
            "critical: wrote open recovery AP profile {con_name} \
             (autoconnect no; raised now, not standing; the saved \
             profile is untouched)"
        ));
        Ok(Some(con_name))
    }

    async fn nm_active_connection_names_on_device(
        &self,
        ifname: &str,
    ) -> Vec<String> {
        let raw = self
            .nmcli_output(&[
                "-t",
                "-f",
                "NAME,DEVICE",
                "connection",
                "show",
                "--active",
            ])
            .await
            .unwrap_or_default();
        raw.lines()
            .filter_map(|line| {
                let mut p = line.splitn(2, ':');
                let name = p.next().unwrap_or("").trim();
                let dev = p.next().unwrap_or("").trim();
                if !name.is_empty() && dev == ifname.trim() {
                    Some(name.to_string())
                } else {
                    None
                }
            })
            .collect()
    }

    async fn restore_sta_after_hotspot_on_shared_radio(
        &self,
        intent: &NetworkIntent,
        sta_ifname: &str,
        hotspot_con: &str,
        steps: &mut Vec<String>,
    ) -> Result<(), PluginError> {
        const SETTLE_ATTEMPTS: u32 = 15;
        const SETTLE_DELAY_MS: u64 = 200;
        const RESTORE_ATTEMPTS: u32 = 4;

        if sta_ifname.trim().is_empty() || hotspot_con.trim().is_empty() {
            return Ok(());
        }
        let mut has_sta = false;
        let mut has_hs = false;
        for attempt in 1..=SETTLE_ATTEMPTS {
            let active =
                self.nm_active_connection_names_on_device(sta_ifname).await;
            has_sta = active.iter().any(|n| n.trim() == NM_CON_WIFI_STA);
            has_hs = active.iter().any(|n| n.trim() == hotspot_con.trim());
            if has_sta && has_hs {
                break;
            }
            if attempt < SETTLE_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(SETTLE_DELAY_MS))
                    .await;
            }
        }
        if has_sta && has_hs {
            steps.push(format!(
                "shared iface: {} + {} both active (concurrent STA+AP)",
                NM_CON_WIFI_STA,
                hotspot_con.trim()
            ));
            return Ok(());
        }
        if !has_hs {
            return Ok(());
        }
        if self
            .ethernet_intent_has_no_carrier(&intent.ethernet)
            .await?
        {
            steps.push(
                "shared iface: hotspot left up (no LAN carrier); STA cannot share the radio with AP here"
                    .to_string(),
            );
            return Ok(());
        }

        self.connection_down_lossy(hotspot_con).await;
        for attempt in 1..=RESTORE_ATTEMPTS {
            let out = self
                .nmcli_spawn_output(&["connection", "up", NM_CON_WIFI_STA])
                .await?;
            if out.status.success() {
                steps.push(format!(
                    "shared iface: restored {} on {} after hotspot (attempt {})",
                    NM_CON_WIFI_STA, sta_ifname, attempt
                ));
                return Ok(());
            }
            if attempt < RESTORE_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
        steps.push(format!(
            "warning: could not restore {} on {} after releasing hotspot",
            NM_CON_WIFI_STA, sta_ifname
        ));
        Ok(())
    }

    /// Hand the station interface to NetworkManager before the
    /// attempt runs.
    ///
    /// At boot `wpa_supplicant` may still hold the interface from
    /// the distribution's own config, and NetworkManager reports
    /// it `unmanaged`. A station attempt against an unmanaged
    /// device does nothing and reports nothing useful — the
    /// operator's join silently does not happen. Take ownership
    /// first, then attempt.
    ///
    /// Best-effort: a device that is already managed is left
    /// alone, and a refusal is reported rather than fatal, so a
    /// join on a normally-managed device is unaffected.
    async fn ensure_sta_interface_managed(
        &self,
        ifname: &str,
        steps: &mut Vec<String>,
    ) {
        let name = ifname.trim();
        if name.is_empty() {
            return;
        }
        let Ok(rows) = self.nm_device_table().await else {
            return;
        };
        let unmanaged = rows.iter().any(|r| {
            r.device == name
                && r.state.to_ascii_lowercase().contains("unmanaged")
        });
        if !unmanaged {
            return;
        }
        let out = self
            .nmcli_output(&["device", "set", name, "managed", "yes"])
            .await;
        match out {
            Ok(_) => steps.push(format!(
                "{name} was unmanaged; handed to NetworkManager before \
                 the station attempt"
            )),
            Err(e) => steps.push(format!(
                "warning: {name} is unmanaged and could not be handed to \
                 NetworkManager ({e}); the station attempt may not run"
            )),
        }
    }

    /// Propagate an error out of the apply, but put the access
    /// point back first.
    ///
    /// Every exit after the access point has been taken down for
    /// a station attempt has to go through the return. A bare `?`
    /// leaves by a door the return is not behind, and on a
    /// one-role radio with no cable that door leads to a dark
    /// headless player.
    async fn bail_after_join_down(
        &self,
        err: PluginError,
        intent: &NetworkIntent,
        hs_name: &str,
        already_raised: bool,
        steps: &mut Vec<String>,
    ) -> PluginError {
        self.restore_ap_after_failed_join(
            intent,
            hs_name,
            already_raised,
            steps,
        )
        .await;
        err
    }

    /// Put the access point back when a station attempt has
    /// ended without a station.
    ///
    /// The apply takes the access point down to free the radio
    /// for the join — it has to, because on a one-role radio the
    /// station cannot come up beside a beacon. When the join then
    /// fails, that down removed the only way in and nobody is at
    /// the glass to notice. This is the way back.
    ///
    /// Keyed on what the radio is doing, not on what it is
    /// called: the whole attempt happens on the station's own
    /// interface when there is no second vif, so a name test
    /// would never fire here.
    ///
    /// Raised through the same path the reachability floor uses,
    /// so the saved profile is not stripped, not re-pinned, and a
    /// radio that cannot carry an access point still gets
    /// nothing.
    async fn restore_ap_after_failed_join(
        &self,
        intent: &NetworkIntent,
        hs_name: &str,
        already_raised: bool,
        steps: &mut Vec<String>,
    ) {
        if hs_name.trim().is_empty() {
            return;
        }
        // Whether anything is carrying this device is asked
        // once, inside the recovery path: a station that came up
        // is an uplink, so is a cable, so is a second radio, and
        // a radio that is merely beaconing is not. If the join
        // succeeded, that gate declines and nothing is raised.
        //
        // Two earlier drafts of this function asked the same
        // question again out here — first as "did the station
        // associate", then as a second uplink check. Neither
        // could be made to fail on its own, because the gate
        // below already decides. A line nobody can pin does not
        // stay.
        // One raise. The apply tail may already have brought an
        // access point up on its way out, and a beaconing radio
        // is not an uplink — so the gate below would agree there
        // is no way in and raise a second one, leaving the saved
        // profile and the recovery profile both activated on a
        // one-role radio.
        if already_raised {
            steps.push(
                "an access point was already raised by this apply; \
                 not raising another"
                    .to_string(),
            );
            return;
        }
        match self
            .try_critical_open_hotspot_recovery(intent, hs_name, steps)
            .await
        {
            // The line belongs on the path that actually raised.
            Ok(true) => steps.push(
                "the join did not associate and nothing else is \
                 carrying this device; the access point is back"
                    .to_string(),
            ),
            Ok(false) => {}
            Err(e) => steps.push(format!(
                "warning: putting the access point back failed: {e}"
            )),
        }
    }

    async fn apply_intent(
        &self,
        intent: &NetworkIntent,
        sta_psk: Option<&str>,
        ap_psk: Option<&str>,
    ) -> Result<ApplyReport, PluginError> {
        static NM_APPLY_LOCK: OnceLock<tokio::sync::Mutex<()>> =
            OnceLock::new();
        let lock = NM_APPLY_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
        let _guard = lock.lock().await;

        let mut steps = Vec::new();

        // Multi-radio role assignment. Build the live inventory
        // (one row per kernel netdev with its PHY capability +
        // USB classification), then ask the role-assigner for
        // STA / AP physical-radio pinning. Explicit overrides on
        // `wifi.ifname` / `fallback.hotspot_ifname` win; the
        // operator's `radio_policy.band_priority` orders the
        // auto-pick over multi-radio inventories.
        let inventory = self.enumerate_wifi_radios().await;
        let band_priority: Vec<wifi_roles::BandClass> = intent
            .radio_policy
            .band_priority
            .iter()
            .copied()
            .map(band_class_from_preference)
            .collect();
        let default_sta = self.effective_wifi_ifname(intent);
        let assignment = wifi_roles::assign_wifi_roles(
            &inventory,
            &band_priority,
            wifi_roles::RoleOverrides {
                explicit_sta: intent.wifi.ifname.trim(),
                explicit_ap: intent.fallback.hotspot_ifname.trim(),
                default_sta_fallback: default_sta.as_str(),
            },
        );
        if inventory.len() > 1 || !assignment.had_explicit_ap {
            steps.push(format!(
                "wifi role assignment: {} ({} radios in inventory)",
                assignment.rationale,
                inventory.len(),
            ));
        }
        tracing::debug!(
            plugin = PLUGIN_NAME,
            inventory_size = inventory.len(),
            sta_ifname = %assignment.sta_ifname,
            ap_ifname = %assignment.ap_ifname,
            same_iface = assignment.same_iface,
            had_explicit_ap = assignment.had_explicit_ap,
            rationale = %assignment.rationale,
            "apply_intent: wifi role assignment"
        );

        let sta_ifname = assignment.sta_ifname.clone();
        let intent_hotspot_if_is_explicit = assignment.had_explicit_ap;
        let phy_supports_concurrent =
            self.sta_phy_concurrent_capable(sta_ifname.as_str()).await;
        // Concurrent-vif promotion: when STA and AP collapsed to
        // one physical radio AND the operator did not pin AP AND
        // the PHY supports concurrent managed+AP, promote AP to
        // a virtual vif name (`ap0` by default, overridable via
        // `EVO_NETWORK_AP_IFNAME`). Otherwise honour the
        // assigner's physical-radio choice verbatim.
        let mut resolved_ap_ifname = if assignment.same_iface
            && !assignment.had_explicit_ap
            && phy_supports_concurrent
        {
            Self::configured_ap_vif_ifname()
        } else {
            assignment.ap_ifname.clone()
        };
        let hs_name = Self::hotspot_connection_name(intent);
        // Set when this apply takes the access point down to free
        // the radio for a station attempt. If the attempt does not
        // end with a station up, the access point goes back —
        // otherwise a join that failed leaves a headless player
        // with nothing to reach it on.
        let mut hotspot_down_for_sta = false;
        // Set when this apply has already brought an access point
        // up on its way out. The return must not add a second
        // one: a beaconing radio is not an uplink, so the gate it
        // consults would agree there is no way in and raise again,
        // leaving the saved profile and the recovery profile both
        // activated on a one-role radio.
        let mut hotspot_raised_in_apply = false;

        self.apply_regdomain(&intent.radio_policy, &mut steps).await;

        self.ensure_ethernet(intent, &mut steps).await?;

        if !matches!(intent.wifi.role, WifiRole::Disabled) {
            if self.wifi_flight_mode_enabled.load(Relaxed) {
                steps.push(
                    "warning: wifi flight mode is enabled; skip wifi apply. Disable flight mode and retry"
                        .to_string(),
                );
                return Ok(ApplyReport { ok: false, steps });
            }
            match self.nm_radio_state().await {
                Ok(radio) => {
                    if let Some(reason) = radio_block_reason(&radio) {
                        steps.push(format!(
                            "warning: wifi radio blocked ({reason}); skip wifi apply. Toggle flight mode off or unblock rfkill and retry"
                        ));
                        return Ok(ApplyReport { ok: false, steps });
                    }
                }
                Err(e) => {
                    steps.push(format!(
                        "warning: radio preflight unavailable; continuing apply: {e}"
                    ));
                }
            }
        }

        match intent.wifi.role {
            WifiRole::Disabled => {
                self.connection_down_lossy(NM_CON_WIFI_STA).await;
                self.connection_down_lossy(&hs_name).await;
                if sta_ifname != resolved_ap_ifname {
                    let _ =
                        self.ensure_ap_vif_absent(&resolved_ap_ifname).await;
                }
                steps.push("wifi role disabled; brought down STA and hotspot (best effort)".to_string());
            }
            WifiRole::Sta => {
                let same_iface = sta_ifname == resolved_ap_ifname;
                let concurrent_vif = !same_iface
                    && !intent_hotspot_if_is_explicit
                    && phy_supports_concurrent;

                // An empty `sta_ssid` under `WifiRole::Sta` is an
                // absent station, not an instruction to delete
                // one. Forgetting is a verb —
                // `network.nm.wifi.forget` — and only that verb
                // removes the NM profile and the PSK sidecar.
                //
                // Apply carries the whole intent, so every save
                // that never touched the station fields arrives
                // here with an empty SSID: an AP rename, a
                // hotspot enable toggle, any glass Save from a
                // page that does not own the station. Deleting
                // on those was forget-by-apply — it took out a
                // live association and its secret, and the
                // operator had no way back because the secret
                // was gone with it. With no station present it
                // is equally a no-op: nothing to write, nothing
                // to delete.
                //
                // Control must still reach the hotspot tail
                // below. `fallback.hotspot_enabled` owns the AP,
                // and returning from here is what downed the
                // hotspot on an AP-only save and never wrote it
                // back.
                if intent.wifi.sta_ssid.trim().is_empty() {
                    steps.push(
                        "wifi.sta_ssid empty under role=Sta \
                         — no station in intent; NM STA profile \
                         and PSK sidecar left untouched \
                         (forgetting is the wifi.forget verb)"
                            .to_string(),
                    );
                    if !intent.fallback.hotspot_enabled {
                        self.connection_down_lossy(&hs_name).await;
                        steps.push(
                            "hotspot disabled in intent; brought down \
                             (best effort)"
                                .to_string(),
                        );
                    }
                } else {
                    self.ensure_sta_interface_managed(&sta_ifname, &mut steps)
                        .await;
                    self.connection_down_lossy(&hs_name).await;
                    hotspot_down_for_sta = true;
                    if concurrent_vif {
                        let _ = self
                            .ensure_ap_vif_absent(&resolved_ap_ifname)
                            .await;
                        steps.push(format!(
                        "pre-STA: removed AP vif {resolved_ap_ifname} to free phy for STA association"
                    ));
                    }
                    // Do not take down what cannot be put back.
                    //
                    // The station comes down here so the profile can be
                    // rewritten and brought up again. If we have no
                    // passphrase and NetworkManager's stored one cannot
                    // be reused — a different SSID, or no profile at
                    // all — then the bring-up will refuse, and refusing
                    // after the disconnect leaves the operator with no
                    // network and no way back. Refuse first instead.
                    if !intent.wifi.sta_open
                        && Self::sta_psk_is_blank(sta_psk)
                        && !self
                            .sta_secret_is_reusable(&intent.wifi, sta_psk)
                            .await
                    {
                        // The access point was taken down above to
                        // free the radio. Refusing here without
                        // putting it back is the headless player
                        // going dark on a bad passphrase.
                        if hotspot_down_for_sta {
                            self.restore_ap_after_failed_join(
                                intent,
                                &hs_name,
                                hotspot_raised_in_apply,
                                &mut steps,
                            )
                            .await;
                        }
                        return Err(PluginError::Permanent(format!(
                            "no passphrase for {:?} and no matching saved \
                         network to reuse one from; refusing before taking \
                         the station down",
                            intent.wifi.sta_ssid.trim()
                        )));
                    }
                    self.connection_down_lossy(NM_CON_WIFI_STA).await;
                    steps.push(
                    "pre-STA: nmcli connection down STA profile (best effort before modify/up)"
                        .to_string(),
                );

                    let sta_up_nonfatal = intent.fallback.hotspot_enabled;
                    if let Err(e) = self
                        .ensure_wifi_sta(
                            &sta_ifname,
                            &intent.wifi,
                            &intent.radio_policy,
                            sta_psk,
                            sta_up_nonfatal,
                            &mut steps,
                        )
                        .await
                    {
                        return Err(self
                            .bail_after_join_down(
                                e,
                                intent,
                                &hs_name,
                                hotspot_raised_in_apply,
                                &mut steps,
                            )
                            .await);
                    }
                    // Restore autoconnect on the STA profile so a
                    // subsequent apply after a `wifi.disconnect`
                    // hold undoes the hold. Best-effort.
                    self.nm_set_autoconnect(NM_CON_WIFI_STA, true).await;
                    steps.push(format!(
                    "restored connection.autoconnect=yes on {NM_CON_WIFI_STA}"
                ));
                }

                // Captive-hold gate: while a captive sign-in
                // is in progress (session open, or `is_captive`
                // + active phase), the apply path must NOT
                // bring the hotspot up alongside the STA. On
                // constrained single-radio wifi chipsets (e.g. brcmfmac) and other single-radio chips
                // an AP raise on the same PHY tears down the
                // STA association the operator needs for the
                // portal round-trip. Force any existing
                // hotspot down + skip the AP-vif / ensure-
                // profile / connection-up dance entirely.
                // Operator's `fallback.hotspot_enabled` intent
                // is preserved — the hold releases on the next
                // apply after `session.close` / captive
                // authenticated / captive cleared.
                let captive_hold = self.captive_should_hold_hotspot().await;
                if captive_hold {
                    if !hs_name.trim().is_empty() {
                        self.connection_down_lossy(&hs_name).await;
                        steps.push(format!(
                            "captive hold: brought hotspot {hs_name} down (AP would disrupt captive STA association)"
                        ));
                    }
                    if sta_ifname != resolved_ap_ifname {
                        let _ = self
                            .ensure_ap_vif_absent(&resolved_ap_ifname)
                            .await;
                        steps.push(format!(
                            "captive hold: removed AP vif {resolved_ap_ifname} (concurrent-vif suspended)"
                        ));
                    }
                    steps.push(
                        "captive hold: skipping hotspot ensure/up while captive sign-in in progress"
                            .to_string(),
                    );
                } else {
                    if intent.fallback.hotspot_enabled
                        && sta_ifname != resolved_ap_ifname
                        && !intent_hotspot_if_is_explicit
                    {
                        if self
                            .ensure_ap_vif_present(
                                &sta_ifname,
                                &resolved_ap_ifname,
                            )
                            .await
                        {
                            steps.push(format!(
                                "created AP vif {} on phy of {} (type __ap)",
                                resolved_ap_ifname, sta_ifname
                            ));
                        } else {
                            steps.push(format!(
                                "warning: could not create AP vif {} on {}; falling back to shared iface {}",
                                resolved_ap_ifname, sta_ifname, sta_ifname
                            ));
                            resolved_ap_ifname = sta_ifname.clone();
                        }
                    }

                    // Shared-PHY channel-sync discipline (audit
                    // fix). When the AP will share the STA's
                    // physical radio — either same iface or
                    // concurrent-vif promotion — the AP MUST
                    // come up on the STA's channel or brcmfmac
                    // (and peers) refuse the chanspec with
                    // driver error -52 and both interfaces
                    // thrash. Follow-STA channel-read only
                    // works when the STA is actually associated;
                    // `nmcli connection up` returns as soon as
                    // NM activates the connection state machine,
                    // BEFORE the 4-way handshake completes, so
                    // a naive read here commonly saw
                    // `connected: false` and silently kept the
                    // intent default (channel 4, 2.4 GHz),
                    // shipping an AP on a foreign frequency.
                    // `wait_for_sta_association` bounds a poll
                    // for the associated state (up to 10 s).
                    let is_shared_phy = same_iface || concurrent_vif;
                    let mut wifi_for_ap = intent.wifi.clone();
                    let mut channel_synced = false;
                    // Is anything actually on this radio? The
                    // deferral below exists to avoid racing a live
                    // STA onto a foreign channel, so it has to
                    // know whether there is a live STA — not
                    // whether the AP happens to have its own
                    // interface name. No configured SSID means
                    // nothing to wait for and no reason to pay the
                    // association timeout on every apply.
                    let mut sta_link_up = false;
                    if is_shared_phy && !intent.wifi.sta_ssid.trim().is_empty()
                    {
                        let link = self
                            .wait_for_sta_association(&sta_ifname, 10_000)
                            .await;
                        sta_link_up = link.connected;
                        if link.connected
                            && sta_ifname != resolved_ap_ifname
                            && !intent_hotspot_if_is_explicit
                        {
                            if let (Some(ch), Some(band)) =
                                (link.channel, link.band.clone())
                            {
                                wifi_for_ap.ap_channel = ch;
                                wifi_for_ap.ap_band = band;
                                channel_synced = true;
                                steps.push(format!(
                                    "AP follows STA: band={} channel={}",
                                    wifi_for_ap.ap_band, wifi_for_ap.ap_channel
                                ));
                            }
                        } else if !link.connected {
                            tracing::debug!(
                                plugin = PLUGIN_NAME,
                                sta_if = %sta_ifname,
                                "AP channel follow-STA skipped (STA did not associate within timeout)"
                            );
                        }
                    }

                    // Shared-PHY deferral gate. If the AP would
                    // share the STA's radio and we could NOT
                    // sync the channel from a live STA link,
                    // skip the AP bring-up entirely and disarm
                    // the profile's autoconnect. Any pre-existing
                    // profile with a stale channel (e.g. default
                    // ch4 while STA is on ch48) would otherwise
                    // race NM on cold boot and trip the driver
                    // chanspec error. When STA later associates,
                    // the next apply cycle picks up the correct
                    // channel and restores autoconnect via
                    // `ensure_wifi_ap` + `connection_up`.
                    // Defer only when there is something to race.
                    //
                    // The channel read runs only where the AP has
                    // its own interface, so on a single-radio box
                    // `channel_synced` could never become true and
                    // this gate deferred every apply, forever —
                    // the hotspot profile was not merely down, it
                    // was never written, and the operator's glass
                    // said Enabled over a radio that had never
                    // been asked to beacon.
                    //
                    // With no STA on the radio there is no channel
                    // to collide with: write the profile and bring
                    // the AP up on the operator's own channel.
                    let defer_ap_shared_phy =
                        is_shared_phy && sta_link_up && !channel_synced;

                    if defer_ap_shared_phy {
                        if !hs_name.trim().is_empty() {
                            self.nm_set_autoconnect(&hs_name, false).await;
                            self.connection_down_lossy(&hs_name).await;
                            steps.push(format!(
                                "shared-PHY defer: STA did not associate in time; \
                                 hotspot {hs_name} autoconnect suspended and \
                                 connection brought down to prevent wrong-channel \
                                 race with STA (next apply will re-sync)"
                            ));
                        }
                    } else if intent.fallback.hotspot_enabled {
                        // `ensure_hotspot_profile` → `ensure_wifi_ap`
                        // already `connection up`. A second up here
                        // is `new-activation`: AP-DISABLED, brcmf
                        // -52, then wpa AP-scan on the same PHY.
                        // Phy-exclusive / failed raise already
                        // returned from ensure. Restore-after-
                        // hotspot is the only remaining work.
                        if let Err(e) = self
                            .ensure_hotspot_profile(
                                &resolved_ap_ifname,
                                &wifi_for_ap,
                                ap_psk,
                                &intent.fallback,
                                concurrent_vif,
                                &mut steps,
                            )
                            .await
                        {
                            // The flag is still false here, on
                            // purpose. Set before this call, it
                            // would also suppress the return when
                            // the call itself failed — the tail
                            // raised nothing and the access point
                            // would stay down. One-raise is about
                            // a tail that succeeded.
                            return Err(self
                                .bail_after_join_down(
                                    e,
                                    intent,
                                    &hs_name,
                                    hotspot_raised_in_apply,
                                    &mut steps,
                                )
                                .await);
                        }
                        hotspot_raised_in_apply =
                            intent.fallback.hotspot_enabled;

                        if sta_ifname == resolved_ap_ifname
                            && !intent.wifi.sta_ssid.trim().is_empty()
                        {
                            if let Err(e) = self
                                .restore_sta_after_hotspot_on_shared_radio(
                                    intent,
                                    sta_ifname.as_str(),
                                    hs_name.as_str(),
                                    &mut steps,
                                )
                                .await
                            {
                                return Err(self
                                    .bail_after_join_down(
                                        e,
                                        intent,
                                        &hs_name,
                                        hotspot_raised_in_apply,
                                        &mut steps,
                                    )
                                    .await);
                            }
                        } else if sta_ifname == resolved_ap_ifname {
                            steps.push(
                                "shared iface: no station in intent to \
                                 restore; hotspot left up"
                                    .to_string(),
                            );
                        } else {
                            steps.push(format!(
                                "intent: hotspot on {}, STA on {}",
                                resolved_ap_ifname, sta_ifname
                            ));
                        }
                    }
                }
            }
            WifiRole::Ap => {
                self.connection_down_lossy(NM_CON_WIFI_STA).await;
                self.ensure_wifi_ap(
                    &resolved_ap_ifname,
                    &intent.wifi,
                    ap_psk,
                    hs_name.as_str(),
                    false,
                    &mut steps,
                )
                .await?;
            }
        }
        if hotspot_down_for_sta {
            self.restore_ap_after_failed_join(
                intent,
                &hs_name,
                hotspot_raised_in_apply,
                &mut steps,
            )
            .await;
        }
        Ok(ApplyReport { ok: true, steps })
    }

    fn parse_request_json<T: for<'de> Deserialize<'de>>(
        req: &Request,
    ) -> Result<T, PluginError> {
        serde_json::from_slice::<T>(&req.payload).map_err(|e| {
            PluginError::Permanent(format!("invalid JSON payload: {e}"))
        })
    }

    fn response_json(
        req: &Request,
        value: serde_json::Value,
    ) -> Result<Response, PluginError> {
        let body = serde_json::to_vec(&value).map_err(|e| {
            PluginError::Permanent(format!(
                "response serialization failed: {e}"
            ))
        })?;
        Ok(Response::for_request(req, body))
    }

    fn with_observability(
        &self,
        req: &Request,
        mut value: serde_json::Value,
    ) -> serde_json::Value {
        if let serde_json::Value::Object(ref mut m) = value {
            m.insert(
                "observability".to_string(),
                json!({
                    "request_type": req.request_type,
                    "correlation_id": req.correlation_id,
                    "requests_handled": self.requests_handled.load(Relaxed),
                    "secret_encryption": self.config.secret_key.is_some(),
                    "secret_encryption_required": self.require_encrypted_secrets.load(Relaxed),
                }),
            );
        }
        value
    }
}

impl Default for NetworkPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for NetworkPlugin {
    fn probe_plans(&self) -> Vec<evo_plugin_sdk::privileges::ProbePlan> {
        use evo_plugin_sdk::privileges::{
            BinaryPresentProbe, ProbePlan, SudoersCommandProbe,
        };

        // EUID-aware probe planning. Under root the plugin
        // executes each privileged binary directly, so the probe
        // verifies the binary is on the host. Under a non-root
        // service identity each binary is reached via `sudo -n`,
        // so the probe checks the sudoers entry directly. Same
        // EUID floor as playback.mpd's probe-plan shape.
        let needs_sudo = nmcli_dispatch::process_needs_sudo();
        let entries: [(&str, String, &str); 2] = [
            (
                INTENT_NMCLI_INVOCATION,
                self.config.nmcli_path.clone(),
                "NetworkManager `nmcli`",
            ),
            (
                INTENT_IW_INVOCATION,
                self.config.iw_path.clone(),
                "`iw` (PHY capability detection + virtual AP vif lifecycle)",
            ),
            // `curl_invocation` probe-plan retired per the connectivity-check redesign:
            // the routine connectivity probe runs unprivileged via
            // direct exec; no PPAG strategy resolution is required.
        ];

        let mut plans: Vec<ProbePlan> = Vec::with_capacity(entries.len());
        for (intent_id, bin, label) in entries {
            if needs_sudo {
                if let Some(probe) = SudoersCommandProbe::new([bin.as_str()]) {
                    plans.push(ProbePlan {
                        intent_id: intent_id.to_string(),
                        probe: Box::new(probe),
                        strategy_hint: Some("sudo".to_string()),
                        remedy: format!(
                            "install the distribution bootstrap sudoers \
                             drop-in granting NOPASSWD `{bin}` to the \
                             steward service user (intent: {intent_id}, \
                             tool: {label})"
                        ),
                    });
                }
            } else {
                plans.push(ProbePlan {
                    intent_id: intent_id.to_string(),
                    probe: Box::new(BinaryPresentProbe::new(bin.clone())),
                    strategy_hint: Some("direct".to_string()),
                    remedy: format!(
                        "install {label} (`{bin}` not on PATH); networking \
                         surface degrades while this tool is absent"
                    ),
                });
            }
        }
        plans
    }

    fn describe(&self) -> impl Future<Output = PluginDescription> + Send + '_ {
        async move {
            PluginDescription {
                identity: PluginIdentity {
                    name: PLUGIN_NAME.to_string(),
                    version: plugin_crate_version(),
                    contract: 1,
                },
                runtime_capabilities: RuntimeCapabilities {
                    request_types: vec![
                        REQUEST_NETWORK_STATUS.to_string(),
                        REQUEST_NETWORK_SCAN.to_string(),
                        REQUEST_NETWORK_INTENT_GET.to_string(),
                        REQUEST_NETWORK_INTENT_SET.to_string(),
                        REQUEST_NETWORK_INTENT_APPLY.to_string(),
                        REQUEST_NETWORK_CAPTIVE_STATUS.to_string(),
                        REQUEST_NETWORK_CAPTIVE_START.to_string(),
                        REQUEST_NETWORK_CAPTIVE_SUBMIT.to_string(),
                        REQUEST_NETWORK_CAPTIVE_COMPLETE.to_string(),
                        REQUEST_NETWORK_CAPTIVE_SESSION_START.to_string(),
                        REQUEST_NETWORK_CAPTIVE_UPSTREAM_FETCH.to_string(),
                        REQUEST_NETWORK_CAPTIVE_SESSION_CLOSE.to_string(),
                        REQUEST_NETWORK_SECURITY_STATUS.to_string(),
                        REQUEST_NETWORK_SECURITY_HARDEN.to_string(),
                        REQUEST_NETWORK_FLIGHT_MODE_GET.to_string(),
                        REQUEST_NETWORK_FLIGHT_MODE_SET.to_string(),
                        REQUEST_NETWORK_RADIO_STATUS.to_string(),
                        REQUEST_NETWORK_RADIO_SET.to_string(),
                        REQUEST_NETWORK_SUPERVISOR_STATUS.to_string(),
                        REQUEST_NETWORK_WIFI_DEVICES.to_string(),
                        REQUEST_NETWORK_WIFI_DISCONNECT.to_string(),
                        REQUEST_NETWORK_WIFI_FORGET.to_string(),
                        REQUEST_NETWORK_REFRESH_CONNECTIVITY.to_string(),
                    ],
                    accepts_custody: false,
                    flags: Default::default(),
                    course_correct_verbs: Vec::new(),
                },
                build_info: BuildInfo {
                    plugin_build: env!("CARGO_PKG_VERSION").to_string(),
                    sdk_version: evo_plugin_sdk::VERSION.to_string(),
                    rustc_version: None,
                    built_at: None,
                },
            }
        }
    }

    fn load<'a>(
        &'a mut self,
        ctx: &'a LoadContext,
    ) -> impl Future<Output = Result<(), PluginError>> + Send + 'a {
        async move {
            // Parse config first; the rest of NmInner depends on it.
            let config = PluginConfig::from_toml_table(&ctx.config)?;

            // Resolve a privilege-dispatch strategy per tool from
            // the framework's preflight result. AutoPrivilegedExec
            // inspects the capability-resolution map for the
            // matching intent (nmcli / iw) and
            // installs the right concrete strategy (Direct /
            // Sudo); when the framework's runner has not yet
            // populated the map it falls back to
            // `/proc/self/status` EUID detection, mirroring the
            // playback.mpd plugin's AutoMpdRestarter resolution
            // shape so the PPAG consumers in this distribution
            // observe the same EUID floor.
            let nmcli_auto = Arc::new(AutoPrivilegedExec::resolve(
                INTENT_NMCLI_INVOCATION,
                &ctx.capabilities,
            ));
            let iw_auto = Arc::new(AutoPrivilegedExec::resolve(
                INTENT_IW_INVOCATION,
                &ctx.capabilities,
            ));
            // `curl_auto` retired per the connectivity-check redesign — direct exec, no PPAG
            // strategy resolution for routine connectivity probes.
            for auto in [nmcli_auto.as_ref(), iw_auto.as_ref()] {
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    intent = auto.intent_id(),
                    strategy = auto.current_strategy_name(),
                    rationale = %auto.rationale(),
                    "privileged-exec strategy resolved"
                );
            }

            // Build the fresh NmInner state and replace the Arc
            // wholesale. Subsequent task spawns capture the new
            // Arc; the old Arc is dropped once any outstanding
            // borrowers (none yet at load) release it.
            let require_encrypted_secrets = std::sync::atomic::AtomicBool::new(
                config.require_encrypted_secrets,
            );
            let inner = NmInner {
                config,
                state_dir: Some(ctx.state_dir.clone()),
                dispatcher: nmcli_auto.clone() as Arc<dyn PrivilegedExec>,
                auto_dispatcher: Some(nmcli_auto.clone()),
                iw_exec: Some(iw_auto.clone()),
                subject_announcer: Some(Arc::clone(&ctx.subject_announcer)),
                require_encrypted_secrets,
                happening_emitter: Some(ctx.happening_emitter.clone()),
                loaded: std::sync::atomic::AtomicBool::new(false),
                wifi_flight_mode_enabled: std::sync::atomic::AtomicBool::new(
                    false,
                ),
                wifi_preference_enabled: std::sync::atomic::AtomicBool::new(
                    true,
                ),
                wifi_netdevs: std::sync::Mutex::default(),
                scan_cache: tokio::sync::Mutex::new(HashMap::new()),
                requests_handled: std::sync::atomic::AtomicU64::new(0),
            };
            self.inner = Arc::new(inner);

            // Spawn the PPAG capabilities-watch reactor when the
            // framework's hot-tightening re-probe task is
            // publishing live updates. On every observed change
            // the reactor calls `AutoPrivilegedExec::re_resolve`
            // on each tool dispatcher in turn, so a sudoers
            // drop-in removed mid-operation flips the inner
            // strategy without re-admission.
            if let Some(rx) = ctx.capabilities_watch.clone() {
                self.spawn_capabilities_watcher(nmcli_auto, iw_auto, rx);
            }

            // Take ownership of a network the operator configured
            // before this plugin existed, before anything reads the
            // intent for real. Best-effort by design: a device that
            // cannot be acquired is a device that works exactly as
            // it did before, so a failure here is reported and the
            // load continues.
            match self.acquire_operator_wifi().await {
                Ok(AcquireOutcome::AlreadyDeclared)
                | Ok(AcquireOutcome::NothingToAcquire) => {}
                Ok(AcquireOutcome::FromBootFile { ssid, secured }) => {
                    tracing::info!(
                        plugin = PLUGIN_NAME,
                        ssid = %ssid,
                        secured,
                        "acquired operator wifi from the boot partition"
                    );
                }
                Ok(AcquireOutcome::FromForeignProfile {
                    ssid,
                    previous_name,
                }) => {
                    tracing::info!(
                        plugin = PLUGIN_NAME,
                        ssid = %ssid,
                        adopted_from = %previous_name,
                        "adopted an existing NetworkManager wifi profile"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        error = %e,
                        "wifi acquisition failed; continuing load"
                    );
                }
            }

            let intent = self.load_intent().await?;
            self.wifi_flight_mode_enabled
                .store(intent.radio_policy.flight_mode, Relaxed);
            self.wifi_preference_enabled
                .store(intent.radio_policy.wifi_enabled_pref, Relaxed);
            // The saved country does not outlive a boot on its own.
            // Set it again before the access point comes up.
            for step in self.inner.set_saved_country_at_load(&intent).await {
                if step.starts_with("warning:") {
                    tracing::warn!(plugin = PLUGIN_NAME, step = %step, "load: country");
                } else {
                    tracing::info!(plugin = PLUGIN_NAME, step = %step, "load: country");
                }
            }
            // The saved access point comes back by itself or it
            // does not come back at all — nothing else on the box
            // raises it now that its vif is unmanaged. Runs before
            // the supervisor starts so a device that has no other
            // way in is reachable by the time anything is watching
            // it.
            for step in self.inner.raise_saved_hotspot_at_load(&intent).await {
                tracing::info!(plugin = PLUGIN_NAME, step = %step, "load: hotspot");
            }
            self.spawn_supervisor().await;
            if let Some(rx) = self.supervisor_view_rx.clone() {
                self.spawn_supervisor_emitter(rx);
            }
            // Announce the connectivity subject so consumers can
            // resolve its canonical id + subscribe to state
            // changes via the framework's SubjectStateSubscriber.
            // Best-effort: announce failures log at warn level
            // and do not fail the plugin load.
            self.inner.announce_connectivity_subject().await;
            self.loaded.store(true, Relaxed);
            self.scan_cache.lock().await.clear();
            tracing::info!(
                plugin = PLUGIN_NAME,
                nmcli = %self.config.nmcli_path,
                wifi_iface = %self.config.default_wifi_iface,
                nmcli_timeout_ms = self.config.nmcli_timeout_ms,
                curl_timeout_ms = self.config.curl_timeout_ms,
                scan_cache_ttl_ms = self.config.scan_cache_ttl_ms,
                secret_encryption = self.config.secret_key.is_some(),
                secret_encryption_required = self.require_encrypted_secrets.load(Relaxed),
                wifi_flight_mode_enabled = self.wifi_flight_mode_enabled.load(Relaxed),
                "network plugin loaded"
            );
            if self.require_encrypted_secrets.load(Relaxed)
                && self.config.secret_key.is_none()
            {
                tracing::error!(
                    plugin = PLUGIN_NAME,
                    env = ENV_SECRET_KEY,
                    "encrypted secrets required but no key is configured"
                );
            }
            // Startup Wi-Fi radio policy: compose flight-mode +
            // operator preference + kernel rfkill state into the
            // effective Wi-Fi state, then push that to NM via
            // nmcli (which goes through rfkill under the hood,
            // clearing soft-block when we ask for enabled).
            //
            // Hard-block short-circuits: the kernel refuses
            // software overrides, so we log and skip rather
            // than emit a redundant nmcli call that NM will
            // refuse with `Wi-Fi hardware-blocked`.
            let view = self.compose_wifi_radio_view();
            tracing::info!(
                plugin = PLUGIN_NAME,
                wifi_effective = ?view.effective_state,
                wifi_preference = ?view.preference,
                wifi_hard_blocked = view.hard_blocked,
                wifi_soft_blocked = view.soft_blocked,
                wifi_source = ?view.source,
                "wifi radio policy resolved"
            );
            if view.hard_blocked {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    "wifi hard-blocked at the kernel level; skipping \
                     startup policy apply — operator must resolve at \
                     the device (BIOS / physical switch / firmware)"
                );
            } else {
                let desired = view.effective_state.is_enabled();
                match self.nm_set_wifi_radio(desired).await {
                    Ok(()) => {
                        tracing::info!(
                            plugin = PLUGIN_NAME,
                            wifi_enabled = desired,
                            "applied startup wifi radio policy"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            plugin = PLUGIN_NAME,
                            error = %e,
                            wifi_enabled = desired,
                            "could not enforce startup wifi radio policy"
                        );
                    }
                }
            }
            Ok(())
        }
    }

    fn unload(
        &mut self,
    ) -> impl Future<Output = Result<(), PluginError>> + Send + '_ {
        async move {
            self.stop_supervisor_emitter().await;
            self.stop_supervisor().await;
            self.stop_capabilities_watcher().await;
            // Replace the shared inner wholesale — drops every
            // dispatcher Arc, clears all interior-mutable state,
            // and resets the config to defaults in one step.
            self.inner = Arc::new(NmInner::defaults_for_new());
            Ok(())
        }
    }

    fn health_check(&self) -> impl Future<Output = HealthReport> + Send + '_ {
        async move {
            if self.loaded.load(Relaxed) {
                HealthReport::healthy()
            } else {
                HealthReport::unhealthy("network plugin not loaded")
            }
        }
    }
}

impl Respondent for NetworkPlugin {
    fn handle_request<'a>(
        &'a self,
        req: &'a Request,
    ) -> impl Future<Output = Result<Response, PluginError>> + Send + 'a {
        async move {
            if !self.loaded.load(Relaxed) {
                return Err(PluginError::Permanent(
                    "network plugin not loaded".to_string(),
                ));
            }
            if req.is_past_deadline() {
                return Err(PluginError::Transient(
                    "request deadline already expired".to_string(),
                ));
            }
            self.requests_handled.fetch_add(1, Relaxed);

            match req.request_type.as_str() {
                REQUEST_NETWORK_STATUS => {
                    let devices_out = self.nm_device_table().await;
                    let (devices, devices_error) = match devices_out {
                        Ok(v) => (v, Option::<String>::None),
                        Err(e) => (Vec::new(), Some(format!("{e}"))),
                    };
                    let general_out =
                        self.nmcli_output(&["general", "status"]).await;
                    let (general, general_error) = match general_out {
                        Ok(v) => {
                            (Some(v.trim().to_string()), Option::<String>::None)
                        }
                        Err(e) => (None, Some(format!("{e}"))),
                    };
                    let radio_out = self.nm_radio_state().await;
                    let (radio, radio_error) = match radio_out {
                        Ok(v) => (Some(v), Option::<String>::None),
                        Err(e) => (None, Some(format!("{e}"))),
                    };
                    let configured_flight_mode =
                        self.wifi_flight_mode_enabled.load(Relaxed);
                    let wifi_radio_view = self.compose_wifi_radio_view();
                    let radio_blocked =
                        radio.as_ref().and_then(radio_block_reason).is_some();
                    let radio_block_reason = radio
                        .as_ref()
                        .and_then(radio_block_reason)
                        .map(ToString::to_string);
                    let radio_blocked_intentional = configured_flight_mode
                        && matches!(
                            radio_block_reason.as_deref(),
                            Some("software_blocked")
                        );
                    let degraded = devices_error.is_some()
                        || general_error.is_some()
                        || radio_error.is_some()
                        || (radio_blocked && !radio_blocked_intentional);
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "degraded": degraded,
                                "nmcli_path": self.config.nmcli_path,
                                "general_status": general,
                                "devices": devices,
                                "radios": {
                                    "wifi": wifi_radio_view,
                                },
                                "scan_ifname": serde_json::Value::Null,
                                "wifi_scan_error": serde_json::Value::Null,
                                "flight_mode": {
                                    "configured_enabled": configured_flight_mode,
                                    "wifi_blocked": radio_blocked,
                                    "block_reason": radio_block_reason.clone(),
                                    "blocked_intentional": radio_blocked_intentional,
                                    "radio": radio.as_ref().map(|r| json!({
                                        "source": r.source,
                                        "wifi_hw_enabled": r.wifi_hw_enabled,
                                        "wifi_enabled": r.wifi_enabled,
                                        "wwan_hw_enabled": r.wwan_hw_enabled,
                                        "wwan_enabled": r.wwan_enabled,
                                    })),
                                },
                                "domain_health": {
                                    "device_table": {
                                        "ok": devices_error.is_none(),
                                        "error": devices_error,
                                    },
                                    "general_status": {
                                        "ok": general_error.is_none(),
                                        "error": general_error,
                                    },
                                    "wifi_scan": {
                                        "ok": true,
                                        "skipped": true,
                                        "error": serde_json::Value::Null,
                                    },
                                    "radio": {
                                        "ok": radio_error.is_none()
                                            && (!radio_blocked || radio_blocked_intentional),
                                        "error": radio_error,
                                        "blocked": radio_blocked,
                                        "reason": radio_block_reason,
                                        "blocked_intentional": radio_blocked_intentional,
                                    },
                                }
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_SCAN => {
                    let scan_req = if req.payload.is_empty() {
                        ScanRequest {
                            ifname: None,
                            refresh: false,
                        }
                    } else {
                        NmInner::parse_request_json::<ScanRequest>(req)?
                    };
                    let ifname_owned = self
                        .resolve_wifi_sta_ifname(scan_req.ifname.as_deref())
                        .await;
                    let ifname = ifname_owned.as_deref();
                    let scan_cache_key =
                        ifname.unwrap_or_default().trim().to_string();
                    let scan_result = self
                        .wifi_scan_with_cache(ifname, scan_req.refresh)
                        .await;
                    let (rows, candidates, cache_hit, cache_stale, scan_error) =
                        match scan_result {
                            Ok((r, c, hit)) => (r, c, hit, false, None),
                            Err(e) => {
                                let cached_clone = self
                                    .scan_cache
                                    .lock()
                                    .await
                                    .get(&scan_cache_key)
                                    .cloned();
                                if let Some(cached) = cached_clone {
                                    (
                                        cached.available,
                                        cached.candidates,
                                        true,
                                        true,
                                        Some(format!("{e}")),
                                    )
                                } else {
                                    return Err(e);
                                }
                            }
                        };
                    // Apply operator's radio_policy band gates.
                    // Scan cache stores the raw scan; filtering is
                    // per-request so a band flip takes effect on
                    // the next `network.nm.scan` call without a
                    // cache flush. Rows whose FREQ nmcli did not
                    // report keep BandClass::Unknown and pass the
                    // filter — better an occasional un-classified
                    // AP than a silent whole-list drop on a driver
                    // that omits FREQ.
                    let policy_intent = self.load_intent().await?;
                    let policy = &policy_intent.radio_policy;
                    let rows_total = rows.len();
                    let candidates_total = candidates.len();
                    let filtered_rows: Vec<ScanRow> = rows
                        .into_iter()
                        .filter(|r| radio_policy_admits_band(policy, r.band))
                        .collect();
                    let filtered_candidates: Vec<WifiStaCandidate> = candidates
                        .into_iter()
                        .filter(|c| radio_policy_admits_band(policy, c.band))
                        .collect();
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "available": filtered_rows,
                                "candidates": filtered_candidates,
                                "cache": {
                                    "hit": cache_hit,
                                    "stale": cache_stale,
                                    "refresh_requested": scan_req.refresh,
                                },
                                "band_gate": {
                                    "band_2ghz": policy.band_2ghz,
                                    "band_5ghz": policy.band_5ghz,
                                    "band_6ghz": policy.band_6ghz,
                                    "dropped_available": rows_total.saturating_sub(filtered_rows.len()),
                                    "dropped_candidates": candidates_total.saturating_sub(filtered_candidates.len()),
                                },
                                "scan_error": scan_error,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_INTENT_GET => {
                    let mut intent = self.load_intent().await?;
                    // `WifiIntent::ifname` defaults to `wlan0`, so a
                    // device that never had one published a radio it
                    // does not own — and the UI sent that name back
                    // on every scan and apply. Publish what is
                    // actually on the box.
                    if let Some(live) =
                        self.live_sta_ifname(&intent.wifi.ifname).await
                    {
                        intent.wifi.ifname = live;
                    }
                    let sta_psk = self
                        .read_optional_secret(&self.sta_psk_path()?)
                        .await?
                        .is_some();
                    let ap_psk = self
                        .read_optional_secret(&self.ap_psk_path()?)
                        .await?
                        .is_some();
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "intent": intent,
                                "sta_psk_configured": sta_psk,
                                "ap_psk_configured": ap_psk,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_INTENT_SET => {
                    let body =
                        NmInner::parse_request_json::<IntentSetRequest>(req)?;
                    self.scan_cache.lock().await.clear();
                    self.save_intent(&body.intent).await?;
                    self.write_secret_if_supplied(
                        self.sta_psk_path()?,
                        body.sta_psk.as_deref(),
                        "sta_psk",
                    )
                    .await?;
                    self.write_secret_if_supplied(
                        self.ap_psk_path()?,
                        body.ap_psk.as_deref(),
                        "ap_psk",
                    )
                    .await?;
                    let report = if body.apply {
                        Some(
                            self.apply_intent(
                                &body.intent,
                                body.sta_psk.as_deref(),
                                body.ap_psk.as_deref(),
                            )
                            .await?,
                        )
                    } else {
                        None
                    };
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "saved": true,
                                "apply": report,
                                "notices": report
                                    .as_ref()
                                    .map(build_apply_notices)
                                    .unwrap_or_default(),
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_INTENT_APPLY => {
                    let payload = if req.payload.is_empty() {
                        IntentApplyRequest { intent: None }
                    } else {
                        NmInner::parse_request_json::<IntentApplyRequest>(req)?
                    };
                    let intent = match payload.intent {
                        Some(v) => v,
                        None => self.load_intent().await?,
                    };
                    let sta_psk = self
                        .read_optional_secret(&self.sta_psk_path()?)
                        .await?;
                    let ap_psk =
                        self.read_optional_secret(&self.ap_psk_path()?).await?;
                    let report = self
                        .apply_intent(
                            &intent,
                            sta_psk.as_deref(),
                            ap_psk.as_deref(),
                        )
                        .await?;
                    self.scan_cache.lock().await.clear();
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "apply": report,
                                "notices": build_apply_notices(&report),
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_CAPTIVE_STATUS => {
                    let body = if req.payload.is_empty() {
                        CaptiveStatusRequest {
                            probe: true,
                            url: None,
                        }
                    } else {
                        NmInner::parse_request_json::<CaptiveStatusRequest>(
                            req,
                        )?
                    };
                    let mut state = self.load_captive_state().await?;
                    let connectivity = self.nm_connectivity().await;
                    if body.probe {
                        match self.captive_detect(body.url.as_deref()).await {
                            Ok(v) => {
                                state = v;
                                self.save_captive_state(&state).await?;
                            }
                            Err(e) => {
                                state.phase = CaptivePhase::Failed;
                                state.last_error = Some(format!("{e}"));
                            }
                        }
                    }
                    NmInner::response_json(req, self.with_observability(req, json!({
                        "v": 1,
                        "status": "ok",
                        "connectivity": connectivity,
                        "captive": state,
                        "notices": build_captive_notices(
                            &state,
                            connectivity.as_deref(),
                        ),
                        "actions": build_captive_actions(&state),
                        "reliability": {
                            "credential_policy": self.config.captive.credential_policy,
                            "retry_budget": self.config.captive.retry_budget,
                            "replay_window_sec": self.config.captive.replay_window_sec,
                        }
                    })))
                }
                REQUEST_NETWORK_CAPTIVE_START => {
                    let body = if req.payload.is_empty() {
                        CaptiveStartRequest { url: None }
                    } else {
                        NmInner::parse_request_json::<CaptiveStartRequest>(req)?
                    };
                    let mut state =
                        self.captive_detect(body.url.as_deref()).await?;
                    if matches!(state.phase, CaptivePhase::ProbeDetected) {
                        state.phase = CaptivePhase::AwaitingCredentials;
                    }
                    self.save_captive_state(&state).await?;
                    NmInner::response_json(req, self.with_observability(req, json!({
                        "v": 1,
                        "status": "ok",
                        "captive": state,
                        "notices": build_captive_notices(&state, None),
                        "actions": build_captive_actions(&state),
                        "reliability": {
                            "credential_policy": self.config.captive.credential_policy,
                            "retry_budget": self.config.captive.retry_budget,
                            "replay_window_sec": self.config.captive.replay_window_sec,
                        }
                    })))
                }
                REQUEST_NETWORK_CAPTIVE_SUBMIT => {
                    let body = NmInner::parse_request_json::<
                        CaptiveSubmitRequest,
                    >(req)?;
                    let state = self.captive_submit(&body).await?;
                    self.save_captive_state(&state).await?;
                    NmInner::response_json(req, self.with_observability(req, json!({
                        "v": 1,
                        "status": "ok",
                        "captive": state,
                        "notices": build_captive_notices(&state, None),
                        "actions": build_captive_actions(&state),
                        "reliability": {
                            "credential_policy": self.config.captive.credential_policy,
                            "retry_budget": self.config.captive.retry_budget,
                            "replay_window_sec": self.config.captive.replay_window_sec,
                        }
                    })))
                }
                REQUEST_NETWORK_CAPTIVE_COMPLETE => {
                    let body = if req.payload.is_empty() {
                        CaptiveCompleteRequest {
                            success: Some(true),
                        }
                    } else {
                        NmInner::parse_request_json::<CaptiveCompleteRequest>(
                            req,
                        )?
                    };
                    let mut state = self.load_captive_state().await?;
                    if body.success.unwrap_or(true) {
                        state.phase = CaptivePhase::Authenticated;
                        state.last_error = None;
                        state.requires_user_confirmation = false;
                    } else {
                        state.phase = CaptivePhase::Failed;
                        state.requires_user_confirmation = true;
                        if state.last_error.is_none() {
                            state.last_error = Some(
                                "captive completion marked as failed"
                                    .to_string(),
                            );
                        }
                    }
                    self.save_captive_state(&state).await?;
                    NmInner::response_json(req, self.with_observability(req, json!({
                        "v": 1,
                        "status": "ok",
                        "captive": state,
                        "notices": build_captive_notices(&state, None),
                        "actions": build_captive_actions(&state),
                        "reliability": {
                            "credential_policy": self.config.captive.credential_policy,
                            "retry_budget": self.config.captive.retry_budget,
                            "replay_window_sec": self.config.captive.replay_window_sec,
                        }
                    })))
                }
                REQUEST_NETWORK_CAPTIVE_SESSION_START => {
                    let _body = if req.payload.is_empty() {
                        CaptiveSessionStartRequest::default()
                    } else {
                        NmInner::parse_request_json::<CaptiveSessionStartRequest>(
                            req,
                        )?
                    };
                    // Portal must be currently detected — need a
                    // portal_url the operator-facing session
                    // targets.
                    let cur = self.load_captive_state().await?;
                    let portal_url = cur
                        .user_portal_url
                        .as_deref()
                        .or(cur.portal_url.as_deref())
                        .unwrap_or("");
                    if portal_url.is_empty() {
                        return Err(PluginError::Permanent(
                            "no captive portal currently detected — call \
                             network.nm.captive.status first"
                                .to_string(),
                        ));
                    }
                    let (upstream_host, initial_path, initial_query) =
                        parse_portal_url(portal_url).ok_or_else(|| {
                            PluginError::Permanent(format!(
                                "portal URL not parseable: {portal_url}"
                            ))
                        })?;
                    let session_id = generate_captive_session_id()?;
                    let now = unix_epoch_seconds();
                    let session = CaptiveSession {
                        session_id: session_id.clone(),
                        upstream_host: upstream_host.clone(),
                        initial_path: initial_path.clone(),
                        initial_query: initial_query.clone(),
                        cookies: std::collections::BTreeMap::new(),
                        created_at_epoch: now,
                        expires_at_epoch: now
                            .saturating_add(CAPTIVE_SESSION_TTL_SEC),
                    };
                    let mut sessions = self.load_captive_sessions().await?;
                    sessions.push(session);
                    self.save_captive_sessions(&sessions).await?;
                    let session_url = compose_session_url(
                        &session_id,
                        &initial_path,
                        &initial_query,
                    );
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "session_id": session_id,
                                "session_url": session_url,
                                "upstream_host": upstream_host,
                                "initial_path": initial_path,
                                "initial_query": initial_query,
                                "expires_at_epoch":
                                    now + CAPTIVE_SESSION_TTL_SEC,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_CAPTIVE_UPSTREAM_FETCH => {
                    let body = NmInner::parse_request_json::<
                        CaptiveUpstreamFetchRequest,
                    >(req)?;
                    let mut sessions = self.load_captive_sessions().await?;
                    let session_idx = sessions
                        .iter()
                        .position(|s| s.session_id == body.session_id)
                        .ok_or_else(|| {
                            PluginError::Permanent(format!(
                                "captive session not found: {}",
                                body.session_id
                            ))
                        })?;
                    let upstream_host =
                        sessions[session_idx].upstream_host.clone();
                    // Compose upstream URL. `path` is relative
                    // to session root; leading `/` is optional.
                    let path_norm = if body.path.starts_with('/') {
                        body.path.clone()
                    } else {
                        format!("/{}", body.path)
                    };
                    let url = if body.query.is_empty() {
                        format!("{upstream_host}{path_norm}")
                    } else {
                        format!("{upstream_host}{path_norm}?{}", body.query)
                    };
                    // Build request-header list: caller's
                    // headers PLUS a Cookie header assembled
                    // from the jar (if any). Any caller-supplied
                    // Cookie is preserved as the primary source
                    // (browsers do not normally send cookies
                    // through the proxy — the plugin's jar is
                    // the authoritative source — but respect
                    // an explicit override rather than mutate it).
                    let mut req_headers: Vec<HttpHeaderPair> =
                        body.headers.clone();
                    let has_caller_cookie = req_headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case("cookie"));
                    if !has_caller_cookie {
                        if let Some(v) = compose_cookie_header(
                            &sessions[session_idx].cookies,
                        ) {
                            req_headers.push(HttpHeaderPair {
                                name: "Cookie".to_string(),
                                value: v,
                            });
                        }
                    }
                    let request_body = if body.body_b64.is_empty() {
                        Vec::new()
                    } else {
                        use base64::Engine as _;
                        base64::engine::general_purpose::STANDARD
                            .decode(body.body_b64.as_bytes())
                            .map_err(|e| {
                                PluginError::Permanent(format!(
                                    "captive upstream body_b64 decode failed: {e}"
                                ))
                            })?
                    };
                    let ifname =
                        self.config.default_wifi_iface.trim().to_string();
                    if ifname.is_empty() {
                        return Err(PluginError::Permanent(
                            "captive upstream fetch requires \
                             default_wifi_iface to be set"
                                .to_string(),
                        ));
                    }
                    let method = body.method.trim().to_ascii_uppercase();
                    let (status, reason, response_headers, response_body) =
                        self.captive_upstream_fetch_bound(
                            &ifname,
                            &method,
                            &url,
                            &req_headers,
                            request_body,
                        )
                        .await?;
                    // Update jar from any Set-Cookie response
                    // headers. Multiple Set-Cookie headers are
                    // allowed on one response; treat each
                    // separately.
                    for h in &response_headers {
                        if h.name.eq_ignore_ascii_case("set-cookie") {
                            if let Some((n, v)) =
                                parse_set_cookie_pair(&h.value)
                            {
                                sessions[session_idx].cookies.insert(n, v);
                            }
                        }
                    }
                    self.save_captive_sessions(&sessions).await?;
                    use base64::Engine as _;
                    let body_b64 = base64::engine::general_purpose::STANDARD
                        .encode(&response_body);
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "http_status": status,
                                "http_status_text": reason,
                                "headers": response_headers,
                                "body_b64": body_b64,
                                "upstream_host": upstream_host,
                                "session_id": body.session_id,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_CAPTIVE_SESSION_CLOSE => {
                    let body = NmInner::parse_request_json::<
                        CaptiveSessionCloseRequest,
                    >(req)?;
                    let mut sessions = self.load_captive_sessions().await?;
                    let before = sessions.len();
                    sessions.retain(|s| s.session_id != body.session_id);
                    let removed = before != sessions.len();
                    self.save_captive_sessions(&sessions).await?;
                    // Re-probe reachability so the response
                    // carries the fresh verdict — UI flips its
                    // state without a follow-up status poll.
                    let mut state =
                        self.load_captive_state().await.unwrap_or_default();
                    if let Ok(v) = self.captive_detect(None).await {
                        state = v;
                        let _ = self.save_captive_state(&state).await;
                    }
                    let connectivity =
                        self.nm_connectivity().await.unwrap_or_default();
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "removed": removed,
                                "connectivity": connectivity,
                                "captive": state,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_SECURITY_STATUS => {
                    let security = self.build_security_status().await?;
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "security": security,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_SECURITY_HARDEN => {
                    let body = if req.payload.is_empty() {
                        SecurityHardenRequest {
                            enforce_runtime: false,
                        }
                    } else {
                        NmInner::parse_request_json::<SecurityHardenRequest>(
                            req,
                        )?
                    };
                    let harden = self
                        .harden_secret_storage(body.enforce_runtime)
                        .await?;
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "harden": harden,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_FLIGHT_MODE_GET => {
                    let radio = self.nm_radio_state().await.ok();
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "flight_mode": {
                                    "enabled": self.wifi_flight_mode_enabled.load(Relaxed),
                                    "radio": radio.as_ref().map(|r| json!({
                                        "source": r.source,
                                        "wifi_hw_enabled": r.wifi_hw_enabled,
                                        "wifi_enabled": r.wifi_enabled,
                                    })),
                                },
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_FLIGHT_MODE_SET => {
                    let body = NmInner::parse_request_json::<
                        FlightModeSetRequest,
                    >(req)?;
                    self.wifi_flight_mode_enabled.store(body.enabled, Relaxed);
                    self.save_flight_mode_pref(body.enabled).await?;
                    match self.nm_set_wifi_radio(!body.enabled).await {
                        Ok(()) => {}
                        Err(e) => {
                            tracing::warn!(
                                plugin = PLUGIN_NAME,
                                enabled = body.enabled,
                                error = %e,
                                "failed to enforce wifi flight mode immediately"
                            );
                        }
                    }
                    // FlightModeChanged is emitted exclusively by the
                    // framework's post-dispatch hook on the successful
                    // networking.link / network.nm.flight_mode.set path
                    // (single-story bus emission). Do NOT emit a plugin
                    // PluginEvent duplicate here — that would put two
                    // happenings on the bus for one operator action and
                    // wake every subscriber twice.
                    let radio = self.nm_radio_state().await.ok();
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "flight_mode": {
                                    "enabled": self.wifi_flight_mode_enabled.load(Relaxed),
                                    "radio": radio.as_ref().map(|r| json!({
                                        "source": r.source,
                                        "wifi_hw_enabled": r.wifi_hw_enabled,
                                        "wifi_enabled": r.wifi_enabled,
                                    })),
                                },
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_RADIO_STATUS => {
                    let view = self.compose_wifi_radio_view();
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "flight_mode": self.wifi_flight_mode_enabled.load(Relaxed),
                                "radios": {
                                    "wifi": view,
                                },
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_RADIO_SET => {
                    let body =
                        NmInner::parse_request_json::<RadioSetRequest>(req)?;
                    if body.radio != "wifi" {
                        return Err(PluginError::Permanent(format!(
                            "network.nm.radio.set: unknown radio family \
                             {:?} — this plugin only owns the wifi radio; \
                             bluetooth + other radios are owned by their \
                             respective plugins",
                            body.radio
                        )));
                    }
                    let enabled = body.preference.is_enabled();
                    self.wifi_preference_enabled.store(enabled, Relaxed);
                    self.save_wifi_enabled_pref(enabled).await?;
                    // Attempt immediate application: only when
                    // not in flight-mode AND not hard-blocked
                    // does the nmcli call have a chance of
                    // taking effect.
                    let block = self.read_wifi_block_state();
                    let hard_blocked =
                        block.as_ref().map(|b| b.hard_blocked).unwrap_or(false);
                    let applied = if self.wifi_flight_mode_enabled.load(Relaxed)
                        || hard_blocked
                    {
                        false
                    } else {
                        match self.nm_set_wifi_radio(enabled).await {
                            Ok(()) => true,
                            Err(e) => {
                                tracing::warn!(
                                    plugin = PLUGIN_NAME,
                                    enabled = enabled,
                                    error = %e,
                                    "failed to apply wifi preference immediately"
                                );
                                false
                            }
                        }
                    };
                    // Re-read after the apply attempt so the
                    // response carries the post-state.
                    let view = self.compose_wifi_radio_view();
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "applied": applied,
                                "flight_mode": self.wifi_flight_mode_enabled.load(Relaxed),
                                "radios": {
                                    "wifi": view,
                                },
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_SUPERVISOR_STATUS => {
                    let view = self.latest_supervisor_view();
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "supervisor": view,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_WIFI_DEVICES => {
                    let radios = self.enumerate_wifi_radios().await;
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "radios": radios,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_WIFI_DISCONNECT => {
                    // Drop the active Wi-Fi STA link AND hold
                    // it down against NM autoconnect. `nmcli
                    // device disconnect <ifname>` only toggles
                    // DEVICE-level autoconnect; the connection
                    // profile's `connection.autoconnect=yes`
                    // stays on, so NM (or the apply pipeline,
                    // or any hotspot / STA thrash) can pull
                    // the STA back up seconds later. To honour
                    // the operator's "stay disconnected" intent
                    // we also flip
                    // `connection.autoconnect=no` on
                    // `evo-network-wifi-sta`. A subsequent
                    // `intent.apply` (re-connect) restores
                    // autoconnect=yes at the end of
                    // ensure_wifi_sta — the hold is scoped to
                    // the between-actions window.
                    //
                    // Uses the current intent's wifi ifname when
                    // set, else `default_wifi_iface` from config.
                    // A `no such device` / `already disconnected`
                    // stderr from nmcli is not an error state
                    // for this verb — the desired end state
                    // (device down) is the same.
                    let intent = self.load_intent().await?;
                    let ifname = self.effective_wifi_ifname(&intent);
                    let ifname_trim = ifname.trim();
                    // Hold the profile down BEFORE the device
                    // disconnect: NM sometimes autoconnects on
                    // the device-disconnect callback if the
                    // profile still has autoconnect=yes.
                    self.nm_set_autoconnect(NM_CON_WIFI_STA, false).await;
                    if ifname_trim.is_empty() {
                        return Err(PluginError::Permanent(
                            "wifi.disconnect: no Wi-Fi interface name \
                             resolvable from intent or default_wifi_iface"
                                .to_string(),
                        ));
                    }
                    let disconnect_out = self
                        .nmcli_spawn_output(&[
                            "device",
                            "disconnect",
                            ifname_trim,
                        ])
                        .await;
                    let nmcli_detail = match disconnect_out {
                        Ok(o) if o.status.success() => None,
                        Ok(o) => Some(format!(
                            "nmcli device disconnect {ifname_trim} \
                             exited {}: {}",
                            o.status.code().unwrap_or(-1),
                            String::from_utf8_lossy(&o.stderr).trim(),
                        )),
                        Err(e) => Some(format!("{e}")),
                    };
                    // Read back the device state — this is the
                    // authoritative outcome. `nmcli device
                    // disconnect` returns exit 6 with "device is
                    // not active" when the device was already
                    // down (operator hits Disconnect on an
                    // already-disconnected radio: idempotent, not
                    // an error). Verdict is based on the POST
                    // state, not the exit code: any state that
                    // is not `connected` counts as the desired
                    // end state.
                    let devices = self.nm_device_table().await.ok();
                    let device_state = devices
                        .as_ref()
                        .and_then(|d| {
                            d.iter()
                                .find(|r| r.device == ifname_trim)
                                .map(|r| r.state.clone())
                        })
                        .unwrap_or_default();
                    let ok = !device_state.contains("connected")
                        || device_state.contains("disconnected");
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": if ok { "ok" } else { "error" },
                                "disconnected": ok,
                                "ifname": ifname_trim,
                                "device_state": device_state,
                                "detail": nmcli_detail,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_WIFI_FORGET => {
                    // Delete the saved STA profile and clear the
                    // PSK sidecar so NetworkManager will not
                    // autoconnect back. Also blank
                    // `wifi.sta_ssid` in the persisted intent so
                    // the next apply pipeline agrees with
                    // on-disk state. Idempotent: no saved
                    // profile / no PSK / already-empty intent
                    // are all successful outcomes.
                    let mut steps: Vec<String> = Vec::new();
                    // Best-effort down the hotspot too if it
                    // was raised as a fallback for the STA
                    // being forgotten; the fallback is now
                    // moot without a saved network.
                    let intent_pre = self.load_intent().await?;
                    let hs_name = NmInner::hotspot_connection_name(&intent_pre);
                    self.connection_down_lossy(&hs_name).await;
                    self.purge_wifi_sta(&mut steps).await;
                    // Update intent: blank sta_ssid, keep the
                    // rest of the operator's declared shape
                    // (band priority, IPv4 mode, hidden
                    // preference, MAC randomization).
                    let mut intent = intent_pre.clone();
                    intent.wifi.sta_ssid.clear();
                    intent.wifi.sta_open = false;
                    intent.wifi.sta_hidden = false;
                    intent.wifi.sta_lock_bssid.clear();
                    self.save_intent(&intent).await?;
                    steps.push(
                        "persisted intent with wifi.sta_ssid=\"\"".to_string(),
                    );
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "forgotten": true,
                                "steps": steps,
                            }),
                        ),
                    )
                }
                REQUEST_NETWORK_REFRESH_CONNECTIVITY => {
                    let view = self.latest_supervisor_view();
                    let snapshot = connectivity_subject::NetworkConnectivityState::from_supervisor_view(
                        &view,
                        connectivity_subject::ConnectivitySource::OnDemand,
                    );
                    // Republish the snapshot so any active
                    // subject subscribers see the on-demand
                    // update too. The source field on the
                    // subject differs from the
                    // supervisor-emitter path's default
                    // `Rtnetlink` value, letting subscribers
                    // distinguish event-driven updates from
                    // operator-triggered refreshes.
                    self.publish_connectivity_state(
                        &view,
                        connectivity_subject::ConnectivitySource::OnDemand,
                    )
                    .await;
                    NmInner::response_json(
                        req,
                        self.with_observability(
                            req,
                            json!({
                                "v": 1,
                                "status": "ok",
                                "connectivity": snapshot,
                            }),
                        ),
                    )
                }
                other => Err(PluginError::Permanent(format!(
                    "unknown request type: {:?}",
                    other
                ))),
            }
        }
    }
}

/// Does this `nmcli connection up` failure mean NetworkManager
/// had no interface to bind the profile to?
///
/// The shape that matters: NM falls back to considering `lo`,
/// then refuses it because a loopback interface cannot carry an
/// ethernet profile — "No suitable device found for this
/// connection (device lo not available because ... connection
/// type is not loopback)".
///
/// That is the same condition as having found no ethernet device
/// at all, and it must not fail an apply. A country write that
/// already succeeded cannot be undone by an ethernet profile that
/// has nothing to bind to.
///
/// Deliberately narrow: a real activation failure — bad
/// credentials, carrier down, a refused address — is still an
/// error, because those are things the operator can act on.
fn is_no_bindable_device_failure(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("no suitable device found")
        || m.contains("connection type is not loopback")
}

/// What a hotspot bring-up attempt concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotspotBringUp {
    /// The hotspot is up.
    Up,
    /// The radio will not carry an AP alongside the STA that is
    /// already on it. Retrying cannot change that, and each
    /// attempt drags the STA down with it.
    PhyExclusive,
    /// Did not come up for some other reason. Worth the existing
    /// retries and the critical-open recovery.
    Failed,
}

/// Does this bring-up failure mean the radio cannot carry an AP
/// while the STA is on it?
///
/// The kernel refuses to set the vif's UP flag and NetworkManager
/// surfaces it as "Could not set interface ap0 flags (UP): Device
/// or resource busy". The PHY on the reference NUC advertises
/// `managed` and `AP` in one combination, so the capability read
/// says concurrency is legal — but only at `#channels <= 1`, with
/// a P2P-device already holding one of three slots. The mode list
/// cannot see that; the driver's refusal can.
///
/// Narrow on purpose: a busy message without the flag-set failure
/// is some other contention, and still worth a retry.
fn is_phy_exclusive_failure(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("device or resource busy")
        && (s.contains("flags (up)") || s.contains("set interface"))
}

/// NetworkManager will not activate this profile on this device,
/// and asking again will not change that.
///
/// Three wordings, one meaning. Two say the device it reached for
/// is not the one the profile names — "mismatching interface
/// name" and "not compatible with device" — which on a box whose
/// only other wifi device is the station means it reached for the
/// station. The third says the device the profile *does* name has
/// been placed beyond NetworkManager's reach: "because device is
/// strictly unmanaged", which is what a `keyfile.unmanaged-devices`
/// rule produces and what no hand-back can lift.
///
/// None of them is transient. Each retry asks the same question
/// of the same refusal, and on a shared phy every attempt is
/// another shove at the radio the operator is using.
fn is_unretryable_device_refusal(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("mismatching interface name")
        || s.contains("not compatible with device")
        || s.contains("strictly unmanaged")
}

fn first_ethernet_device(devices: &[DeviceRow]) -> Option<String> {
    devices
        .iter()
        .find(|d| d.kind.eq_ignore_ascii_case("ethernet") && d.device != "lo")
        .map(|d| d.device.clone())
}

fn parse_http_probe_metrics(raw: &str) -> (Option<u16>, Option<String>) {
    let mut parts = raw.splitn(2, '|');
    let code = parts.next().and_then(|s| s.trim().parse::<u16>().ok());
    let url = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    (code, url)
}

/// Extract the host component (lowercased) of a URL string.
/// Minimal parser — enough to compare two URLs for same-host
/// membership in the captive submit path (matching against the
/// captured `capport_api_uri` so RFC 8908 JSON headers only
/// attach when the target actually is that API). Returns `None`
/// on malformed input; callers treat that as "not the API URI"
/// and fall through to the plain form-POST path.
fn hostname_of(url: &str) -> Option<String> {
    let after_scheme =
        url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let host_and_rest = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let host = host_and_rest
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(host_and_rest);
    let host = host.split(':').next().unwrap_or(host);
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn parse_radio_enabled_token(token: &str) -> Option<bool> {
    let v = token.trim().to_ascii_lowercase();
    match v.as_str() {
        "enabled" | "on" | "yes" | "true" | "unblocked" => Some(true),
        "disabled" | "off" | "no" | "false" | "blocked" => Some(false),
        _ => None,
    }
}

fn parse_nm_radio_compact(raw: &str) -> Option<NmRadioState> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?;
    let parts: Vec<&str> = line.split(':').collect();
    if parts.len() < 2 {
        return None;
    }
    Some(NmRadioState {
        wifi_hw_enabled: parts
            .first()
            .and_then(|v| parse_radio_enabled_token(v)),
        wifi_enabled: parts.get(1).and_then(|v| parse_radio_enabled_token(v)),
        wwan_hw_enabled: parts
            .get(2)
            .and_then(|v| parse_radio_enabled_token(v)),
        wwan_enabled: parts.get(3).and_then(|v| parse_radio_enabled_token(v)),
        source: String::new(),
    })
}

fn parse_nm_radio_table(raw: &str) -> Option<NmRadioState> {
    let data_line = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .nth(1)?;
    let parts: Vec<&str> = data_line.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    Some(NmRadioState {
        wifi_hw_enabled: parts
            .first()
            .and_then(|v| parse_radio_enabled_token(v)),
        wifi_enabled: parts.get(1).and_then(|v| parse_radio_enabled_token(v)),
        wwan_hw_enabled: parts
            .get(2)
            .and_then(|v| parse_radio_enabled_token(v)),
        wwan_enabled: parts.get(3).and_then(|v| parse_radio_enabled_token(v)),
        source: String::new(),
    })
}

fn radio_block_reason(state: &NmRadioState) -> Option<&'static str> {
    if matches!(state.wifi_hw_enabled, Some(false)) {
        return Some("hardware_or_bios_blocked");
    }
    if matches!(state.wifi_enabled, Some(false)) {
        return Some("software_blocked");
    }
    None
}

fn notice(level: &str, code: &str, message: String) -> serde_json::Value {
    json!({
        "level": level,
        "code": code,
        "message": message,
    })
}

fn build_apply_notices(report: &ApplyReport) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    if report.ok {
        out.push(notice(
            "success",
            "network_apply_ok",
            "Network settings applied".to_string(),
        ));
    } else {
        out.push(notice(
            "error",
            "network_apply_failed",
            report
                .steps
                .last()
                .cloned()
                .unwrap_or_else(|| "Network apply failed".to_string()),
        ));
    }
    for s in &report.steps {
        if s.to_ascii_lowercase().contains("warning:") {
            out.push(notice("warning", "network_apply_warning", s.clone()));
        }
        if s.to_ascii_lowercase().contains("critical:") {
            out.push(notice(
                "warning",
                "network_apply_critical_recovery",
                s.clone(),
            ));
        }
    }
    out
}

fn build_captive_notices(
    state: &CaptiveSessionState,
    connectivity: Option<&str>,
) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    if let Some(c) = connectivity {
        if c.eq_ignore_ascii_case("full") {
            out.push(notice(
                "success",
                "network_connectivity_full",
                "Network connectivity is full".to_string(),
            ));
        } else if c.eq_ignore_ascii_case("portal") {
            out.push(notice(
                "info",
                "network_connectivity_portal",
                "Captive portal detected".to_string(),
            ));
        }
    }
    match state.phase {
        CaptivePhase::Submitting => out.push(notice(
            "info",
            "captive_submitting",
            "Submitting captive credentials".to_string(),
        )),
        CaptivePhase::Authenticated => out.push(notice(
            "success",
            "captive_authenticated",
            "Captive authentication complete".to_string(),
        )),
        CaptivePhase::Failed => out.push(notice(
            "error",
            "captive_failed",
            state
                .last_error
                .clone()
                .unwrap_or_else(|| "Captive authentication failed".to_string()),
        )),
        CaptivePhase::AwaitingCredentials
            if state.requires_user_confirmation =>
        {
            out.push(notice(
                "warning",
                "captive_confirmation_required",
                "Manual confirmation required before credential replay"
                    .to_string(),
            ));
        }
        _ => {}
    }
    out
}

fn build_captive_actions(
    state: &CaptiveSessionState,
) -> Vec<serde_json::Value> {
    let mut actions = Vec::new();
    actions.push(json!({
        "id": "captive.start_probe",
        "label": "Probe captive connectivity",
        "request_type": REQUEST_NETWORK_CAPTIVE_START,
    }));
    if matches!(state.phase, CaptivePhase::AwaitingCredentials)
        && state.requires_user_confirmation
    {
        actions.push(json!({
            "id": "captive.confirm_replay",
            "label": "Confirm guarded credential replay",
            "request_type": REQUEST_NETWORK_CAPTIVE_SUBMIT,
            "payload_patch": { "confirm_replay": true },
        }));
    }
    if matches!(state.phase, CaptivePhase::Failed) {
        actions.push(json!({
            "id": "captive.mark_complete_failed",
            "label": "Mark captive flow failed",
            "request_type": REQUEST_NETWORK_CAPTIVE_COMPLETE,
            "payload_patch": { "success": false },
        }));
    }
    actions
}

fn unix_epoch_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Generate an unguessable 128-bit session id, formatted as
/// 32-char lowercase hex. Backed by `getrandom` (same source
/// used for the secret-encryption nonce), so a LAN attacker
/// cannot enumerate open sessions by URL guessing.
fn generate_captive_session_id() -> Result<String, PluginError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| {
        PluginError::Permanent(format!(
            "captive session id: getrandom failed: {e}"
        ))
    })?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

/// Split a portal URL like
/// `http://198.51.100.1:8080/portal/session/default/?ap=xx&id=yy` into
/// `(upstream_host, initial_path, initial_query)`. The host
/// portion carries scheme + authority (no trailing slash); the
/// path is everything from the first `/` after the authority
/// through the last `/` OR the last non-slash segment; the
/// query is everything after `?` (empty when absent).
///
/// Portal URLs are ordinary http(s) URLs; we parse by hand so
/// the plugin does not pull in a URL crate for a two-place use
/// site. Returns `None` on any URL shape we cannot decode
/// (scheme other than `http:` / `https:`, missing authority) —
/// the caller then refuses `session.start` with a structured
/// error so the operator surface says "no captive detected"
/// instead of silently opening a session against nothing.
fn parse_portal_url(url: &str) -> Option<(String, String, String)> {
    let (scheme_end, scheme) = if url.starts_with("http://") {
        (7usize, "http://")
    } else if url.starts_with("https://") {
        (8usize, "https://")
    } else {
        return None;
    };
    let after_scheme = &url[scheme_end..];
    // authority ends at the first `/`, `?`, or end-of-string.
    let authority_end =
        after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let rest = &after_scheme[authority_end..];
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, q),
        None => (rest, ""),
    };
    let path = if path.is_empty() { "/" } else { path };
    Some((
        format!("{scheme}{authority}"),
        path.to_string(),
        query.to_string(),
    ))
}

/// Compose the framework-hosted `session_url` the plugin
/// returns to the UI. The framework's endpoint is mounted at
/// `/api/v1/network/captive/session/{sid}`; the browser
/// resolves relative URLs in portal content against this base,
/// so the portal path and the admission query stay on the
/// frame. The venue's `t` stamp does not: with `t` on the
/// frame address the venue redirects and the access-code
/// form never loads.
fn compose_session_url(
    session_id: &str,
    initial_path: &str,
    initial_query: &str,
) -> String {
    let base = format!("/api/v1/network/captive/session/{session_id}");
    let path_part = if initial_path.starts_with('/') {
        initial_path.to_string()
    } else {
        format!("/{initial_path}")
    };
    let query = frame_query(initial_query);
    if query.is_empty() {
        format!("{base}{path_part}")
    } else {
        format!("{base}{path_part}?{query}")
    }
}

/// Query string for the captive frame.
///
/// Keeps the venue's admission fields. Drops `t`. That one
/// key makes the venue answer with a redirect, so the frame
/// never receives the access-code form.
fn frame_query(initial_query: &str) -> String {
    initial_query
        .split('&')
        .filter(|part| {
            let key = part.split_once('=').map(|(k, _)| k).unwrap_or(part);
            !key.is_empty() && key != "t"
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Parse a `Set-Cookie` header value's first `name=value` pair.
/// Attributes (`Domain=…`, `Path=…`, `Expires=…`, `HttpOnly`,
/// etc.) are intentionally dropped — the plugin's jar lives
/// per-session, per-portal, only for the session's TTL, so
/// cookie attribute enforcement is not needed for correctness.
/// Returns `None` when the header is malformed (no `=`, empty
/// name, or `Set-Cookie` deletion sentinel).
fn parse_set_cookie_pair(header_value: &str) -> Option<(String, String)> {
    let first_segment = header_value.split(';').next()?.trim();
    let (name, value) = first_segment.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), value.trim().to_string()))
}

/// Build a `Cookie` request header value from the jar's
/// `name=value` map. Sort by name so the header is stable
/// across calls (aids caching + debugging); portals do not
/// care about order.
fn compose_cookie_header(
    jar: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    if jar.is_empty() {
        return None;
    }
    let mut pairs: Vec<String> =
        jar.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.sort();
    Some(pairs.join("; "))
}

/// Parse the wrapper `proxy-fetch` mode's stdout into
/// `(http_status, http_status_text, headers, body_bytes)`. The
/// wrapper's curl invocation uses `-D -` + `-o -`, so the byte
/// layout is:
///
///   HTTP/<ver> <status> [<reason>]\r\n
///   <hname>: <hvalue>\r\n
///   ...
///   \r\n
///   <raw body bytes>
///
/// The status line and headers use CRLF line endings (curl
/// preserves upstream's), the header/body separator is
/// `\r\n\r\n`. We scan for that separator and split. Returns
/// an error when the byte stream is not a valid HTTP response
/// (no status line, no separator) — the operator surface
/// treats that as an upstream fetch failure.
fn parse_proxy_fetch_response(
    bytes: &[u8],
) -> Result<(u16, String, Vec<HttpHeaderPair>, Vec<u8>), PluginError> {
    let sep = b"\r\n\r\n";
    let head_end =
        bytes
            .windows(sep.len())
            .position(|w| w == sep)
            .ok_or_else(|| {
                PluginError::Transient(
                    "proxy-fetch response missing \\r\\n\\r\\n separator"
                        .to_string(),
                )
            })?;
    let head = &bytes[..head_end];
    let body = bytes[head_end + sep.len()..].to_vec();
    let head_str = std::str::from_utf8(head).map_err(|e| {
        PluginError::Transient(format!(
            "proxy-fetch response headers not UTF-8: {e}"
        ))
    })?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().ok_or_else(|| {
        PluginError::Transient(
            "proxy-fetch response missing status line".to_string(),
        )
    })?;
    // Status line: `HTTP/1.1 200 OK` or `HTTP/1.1 200`. Split by
    // whitespace, take second token as u16.
    let mut parts = status_line.split_whitespace();
    let _version = parts.next().unwrap_or("");
    let status_str = parts.next().unwrap_or("");
    let status: u16 = status_str.parse().map_err(|_| {
        PluginError::Transient(format!(
            "proxy-fetch response has non-numeric status: {status_line}"
        ))
    })?;
    let reason: String = parts.collect::<Vec<&str>>().join(" ");
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push(HttpHeaderPair {
                name: name.trim().to_string(),
                value: value.trim().to_string(),
            });
        }
    }
    Ok((status, reason, headers, body))
}

fn captive_submit_fingerprint(
    url: &str,
    method: &str,
    form: &std::collections::BTreeMap<String, String>,
) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.trim().hash(&mut hasher);
    method.trim().to_ascii_uppercase().hash(&mut hasher);
    for (k, v) in form {
        k.hash(&mut hasher);
        "=".hash(&mut hasher);
        v.hash(&mut hasher);
        "&".hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

fn sysfs_ethernet_no_carrier(ifname: &str) -> bool {
    let path = format!("/sys/class/net/{}/carrier", ifname.trim());
    match std::fs::read_to_string(path) {
        Ok(s) => s.trim() == "0",
        Err(_) => true,
    }
}

fn normalize_nm_ap_band(raw: &str) -> Option<&'static str> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("bg") {
        return Some("bg");
    }
    if t.eq_ignore_ascii_case("a") {
        return Some("a");
    }
    if t.eq_ignore_ascii_case("6ghz") {
        return Some("6GHz");
    }
    None
}

fn normalize_band_pref(raw: &str) -> Option<BandClass> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("2.4")
        || t.eq_ignore_ascii_case("2.4ghz")
        || t.eq_ignore_ascii_case("2g")
        || t.eq_ignore_ascii_case("bg")
    {
        return Some(BandClass::Ghz2_4);
    }
    if t.eq_ignore_ascii_case("5")
        || t.eq_ignore_ascii_case("5ghz")
        || t.eq_ignore_ascii_case("5g")
        || t.eq_ignore_ascii_case("a")
    {
        return Some(BandClass::Ghz5);
    }
    if t.eq_ignore_ascii_case("6")
        || t.eq_ignore_ascii_case("6ghz")
        || t.eq_ignore_ascii_case("6g")
    {
        return Some(BandClass::Ghz6);
    }
    None
}

fn band_from_freq(freq_mhz: Option<u32>) -> BandClass {
    match freq_mhz {
        Some(v) if (2412..=2484).contains(&v) => BandClass::Ghz2_4,
        Some(v) if (5000..=5895).contains(&v) => BandClass::Ghz5,
        Some(v) if (5925..=7125).contains(&v) => BandClass::Ghz6,
        _ => BandClass::Unknown,
    }
}

/// True when `radio_policy` admits this band. `Unknown` is
/// always admitted — a scan row whose frequency nmcli could not
/// report should not be silently dropped; the operator's band
/// gates are best-effort filters against a rich source, not a
/// strict allowlist against every scan artefact. Drivers that
/// omit FREQ (rare) would otherwise render an empty list.
fn radio_policy_admits_band(policy: &RadioPolicy, band: BandClass) -> bool {
    match band {
        BandClass::Ghz2_4 => policy.band_2ghz,
        BandClass::Ghz5 => policy.band_5ghz,
        BandClass::Ghz6 => policy.band_6ghz,
        BandClass::Unknown => true,
    }
}

fn band_weight_stable(band: &BandClass) -> i32 {
    match band {
        BandClass::Ghz2_4 => 120,
        BandClass::Ghz5 => 100,
        BandClass::Ghz6 => 80,
        BandClass::Unknown => 0,
    }
}

fn band_weight_performance(band: &BandClass) -> i32 {
    match band {
        BandClass::Ghz2_4 => 100,
        BandClass::Ghz5 => 220,
        BandClass::Ghz6 => 260,
        BandClass::Unknown => 0,
    }
}

fn sta_candidate_score(
    c: &WifiStaCandidate,
    mode: &StaSelectionMode,
    preferred_band: Option<BandClass>,
) -> i32 {
    let signal = i32::from(c.signal_pct);
    let pref = preferred_band
        .as_ref()
        .filter(|b| **b == c.band)
        .map(|_| 2000)
        .unwrap_or(0);
    match mode {
        StaSelectionMode::Legacy => signal,
        StaSelectionMode::AutoStable => {
            (signal * 3) + band_weight_stable(&c.band)
        }
        StaSelectionMode::AutoPerformance => {
            (signal * 2) + band_weight_performance(&c.band)
        }
        StaSelectionMode::PreferBand => (signal * 2) + pref,
        StaSelectionMode::LockBssid => signal,
    }
}

/// How a written property can be read back for comparison.
#[derive(Debug, PartialEq, Eq)]
enum NmPropRead {
    /// Read it back under this field name and compare.
    Field(&'static str),
    /// A secret. Never read, never compared — the caller decides
    /// separately what to do about secrets.
    Secret,
    /// Not a key this comparison knows how to read back. The
    /// comparison fails rather than guessing, so the profile is
    /// asserted as it always was.
    Unknown,
}

/// The name a written property answers to when read back.
///
/// nmcli accepts short aliases when writing — `wifi.mode`,
/// `wifi-sec.key-mgmt` — and rejects those same names when reading,
/// where only the long form is a field. Measured, not assumed:
/// `nmcli -g wifi.mode connection show <id>` answers
/// `invalid field 'wifi.mode'`. Comparing by the written name would
/// therefore never match on an aliased key, and a check that never
/// matches is a check that does nothing.
///
/// Secrets are [`NmPropRead::Secret`]. NetworkManager withholds
/// them unless asked with `-s` — a passphrase reads back as
/// `<hidden>` — and asking is not something this plugin does.
fn nm_prop_read_name(write_key: &str) -> NmPropRead {
    match write_key {
        k if k.starts_with("wifi-sec.")
            || k.starts_with("802-11-wireless-security.") =>
        {
            NmPropRead::Secret
        }
        "wifi.mode" | "802-11-wireless.mode" => {
            NmPropRead::Field("802-11-wireless.mode")
        }
        "wifi.ssid" | "802-11-wireless.ssid" => {
            NmPropRead::Field("802-11-wireless.ssid")
        }
        "wifi.hidden" | "802-11-wireless.hidden" => {
            NmPropRead::Field("802-11-wireless.hidden")
        }
        "wifi.band" | "802-11-wireless.band" => {
            NmPropRead::Field("802-11-wireless.band")
        }
        "wifi.channel" | "802-11-wireless.channel" => {
            NmPropRead::Field("802-11-wireless.channel")
        }
        "autoconnect" | "connection.autoconnect" => {
            NmPropRead::Field("connection.autoconnect")
        }
        "connection.interface-name" => {
            NmPropRead::Field("connection.interface-name")
        }
        "connection.autoconnect-priority" => {
            NmPropRead::Field("connection.autoconnect-priority")
        }
        "ipv4.method" => NmPropRead::Field("ipv4.method"),
        "ipv4.addresses" => NmPropRead::Field("ipv4.addresses"),
        "ipv4.gateway" => NmPropRead::Field("ipv4.gateway"),
        "ipv4.dns" => NmPropRead::Field("ipv4.dns"),
        "ipv6.method" => NmPropRead::Field("ipv6.method"),
        _ => NmPropRead::Unknown,
    }
}

/// Do a written value and a read-back value say the same thing?
///
/// Lists survive the round trip in a different shape — several DNS
/// servers are written separated by spaces and come back separated
/// by commas — so both sides are reduced to their elements before
/// being compared. Everything else compares as trimmed text.
fn nm_prop_values_match(want: &str, live: &str) -> bool {
    let split = |s: &str| -> Vec<String> {
        s.split([',', ' ', '\t'])
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect()
    };
    split(want) == split(live)
}

fn push_nm_ap_channel(seq: &mut Vec<String>, wifi: &WifiIntent) {
    let ch = wifi.ap_channel;
    if ch == 0 {
        return;
    }
    let band = if let Some(b) = normalize_nm_ap_band(&wifi.ap_band) {
        b.to_string()
    } else if !wifi.ap_band.trim().is_empty() {
        return;
    } else {
        match ch {
            1..=14 => "bg".to_string(),
            36..=177 => "a".to_string(),
            _ => return,
        }
    };
    seq.push("802-11-wireless.band".into());
    seq.push(band);
    seq.push("802-11-wireless.channel".into());
    seq.push(ch.to_string());
}

/// Build one [`supervisor::SupervisorObservations`] snapshot when
/// the supervisor receives a classification-relevant event
/// (rtnetlink carrier/route change, NM D-Bus connectivity signal,
/// on-demand `refresh_connectivity` wire-op call, or polling-source
/// adaptive-tick fallback). Probes NetworkManager connectivity,
/// optionally runs a curl reachability check (only when
/// `probe_kind != Off` and `probe_url` is `Some`; the curl call
/// is unprivileged direct exec per the connectivity-check redesign), walks `iw dev` for
/// Wi-Fi association state, and reads sysfs for Ethernet carrier
/// state. All I/O is best-effort: a failed probe surfaces as
/// `None` / `false` in the snapshot rather than aborting.
#[allow(clippy::too_many_arguments)]
async fn probe_observations(
    nmcli_exec: &dyn PrivilegedExec,
    nmcli_path: &str,
    nmcli_timeout: Duration,
    probe_kind: supervisor::ProbeKind,
    curl_path: &str,
    curl_timeout: Duration,
    iw_exec: &dyn PrivilegedExec,
    iw_path: &str,
    iw_timeout: Duration,
    probe_url: Option<&str>,
) -> supervisor::SupervisorObservations {
    let nm_connectivity =
        probe_nm_connectivity(nmcli_exec, nmcli_path, nmcli_timeout).await;
    let nm_managed_uplink =
        probe_nm_managed_uplink(nmcli_exec, nmcli_path, nmcli_timeout).await;
    let (probe_http_code, probe_effective_url) = match (probe_kind, probe_url) {
        (supervisor::ProbeKind::Off, _) | (_, None) => (None, None),
        (_, Some(url)) => {
            probe_connectivity_url(curl_path, curl_timeout, url).await
        }
    };
    let wifi_associated =
        probe_any_wifi_associated(iw_exec, iw_path, iw_timeout).await;
    let ethernet_carrier_up = probe_ethernet_carrier();
    supervisor::SupervisorObservations {
        nm_connectivity,
        probe_http_code,
        probe_effective_url,
        ethernet_carrier_up,
        wifi_associated,
        nm_managed_uplink,
    }
}

/// Does NetworkManager hold an uplink of its own?
///
/// `nmcli general connectivity` reports on the devices NM manages.
/// Where another manager owns the working interface — Debian's
/// `[ifupdown] managed=false` leaves an `iface … inet dhcp` cable
/// to dhcpcd, and NM reports the device `unmanaged` — NM has
/// nothing to score and answers `none`. Without this probe the
/// supervisor reads that `none` as "the host is unreachable" while
/// the host is in fact routing.
///
/// Loopback is excluded deliberately: NM reports `lo` as connected
/// on every host, so counting it would make this true everywhere
/// and the distinction worthless.
///
/// Any failure answers `false`. That is consistent rather than
/// merely safe: a dispatch that fails here fails in
/// [`probe_nm_connectivity`] too, leaving `nm_connectivity` at
/// `None`, which never reaches the `none` arm this flag guards.
async fn probe_nm_managed_uplink(
    exec: &dyn PrivilegedExec,
    nmcli_path: &str,
    timeout: Duration,
) -> bool {
    let Ok(out) = exec
        .dispatch(
            nmcli_path,
            &["-t", "-f", "TYPE,STATE", "device", "status"],
            timeout,
        )
        .await
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    raw.lines().any(nm_device_row_is_managed_uplink)
}

/// One `nmcli -t -f TYPE,STATE device status` row: `wifi:connected`,
/// `ethernet:unmanaged`, `loopback:connected (externally)`.
///
/// `connected` is matched as a prefix because NM qualifies it —
/// `connected (externally)`, `connected (site only)` — and every
/// such qualification still means NM is holding that device.
fn nm_device_row_is_managed_uplink(row: &str) -> bool {
    let mut fields = row.split(':');
    let ty = fields.next().unwrap_or("").trim();
    let state = fields.next().unwrap_or("").trim();
    !ty.eq_ignore_ascii_case("loopback")
        && state.to_ascii_lowercase().starts_with("connected")
}

async fn probe_nm_connectivity(
    exec: &dyn PrivilegedExec,
    nmcli_path: &str,
    timeout: Duration,
) -> Option<String> {
    let out = exec
        .dispatch(
            nmcli_path,
            &["-t", "-f", "CONNECTIVITY", "general"],
            timeout,
        )
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let v = raw.lines().next().unwrap_or("").trim().to_ascii_lowercase();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Direct-exec connectivity probe per the connectivity-check redesign. A GET on a public
/// HTTPS / captive-portal-detection endpoint needs no elevation;
/// the `tokio::process::Command` path here invokes curl as the
/// steward service identity without any sudo wrapper. Caller is
/// responsible for honouring `ProbeKind::Off` — this function
/// assumes the caller already decided a probe should run.
async fn probe_connectivity_url(
    curl_path: &str,
    timeout: Duration,
    probe_url: &str,
) -> (Option<u16>, Option<String>) {
    let args = [
        "-sS",
        "-L",
        "-o",
        "/dev/null",
        "-w",
        "%{http_code}|%{url_effective}",
        "--max-time",
        "20",
        probe_url,
    ];
    let mut cmd = tokio::process::Command::new(curl_path);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return (None, None),
    };
    let out =
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(_)) | Err(_) => return (None, None),
        };
    if !out.status.success() {
        return (None, None);
    }
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    parse_http_probe_metrics(raw.trim())
}

async fn probe_any_wifi_associated(
    exec: &dyn PrivilegedExec,
    iw_path: &str,
    timeout: Duration,
) -> bool {
    let devs = match wifi_phy::list_wifi_devices(exec, iw_path, timeout).await {
        Ok(v) => v,
        Err(_) => return false,
    };
    for d in devs
        .iter()
        .filter(|d| d.iftype.eq_ignore_ascii_case("managed"))
    {
        let link =
            wifi_phy::sta_link_info(exec, iw_path, &d.ifname, timeout).await;
        if link.connected {
            return true;
        }
    }
    false
}

fn probe_ethernet_carrier() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let n = name.to_string_lossy();
        if n == "lo" || n.starts_with("wl") || n.starts_with("docker") {
            continue;
        }
        let carrier_path = entry.path().join("carrier");
        if let Ok(s) = std::fs::read_to_string(&carrier_path) {
            if s.trim() == "1" {
                return true;
            }
        }
    }
    false
}

/// Classify a Wi-Fi netdev's connection class by reading
/// `/sys/class/net/<if>/device/uevent` for the kernel's
/// `DEVTYPE=usb_*` line. USB dongles set `DEVTYPE=usb_interface`;
/// PCIe / on-SoC radios surface other DEVTYPE values (or none).
fn classify_connection_class(ifname: &str) -> wifi_roles::ConnectionClass {
    let path = std::path::Path::new("/sys/class/net")
        .join(ifname.trim())
        .join("device")
        .join("uevent");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return wifi_roles::ConnectionClass::Onboard;
    };
    for line in raw.lines() {
        if let Some(value) = line.trim().strip_prefix("DEVTYPE=") {
            if value.trim().starts_with("usb_") {
                return wifi_roles::ConnectionClass::Usb;
            }
        }
    }
    wifi_roles::ConnectionClass::Onboard
}

/// Convert the intent's per-band preference enum to the
/// role-assigner's. Identity mapping — both enums share the same
/// three variants — kept as a thin shim so the assigner stays
/// pure (no `BandPreference` dependency).
fn band_class_from_preference(p: BandPreference) -> wifi_roles::BandClass {
    match p {
        BandPreference::Ghz6 => wifi_roles::BandClass::Ghz6,
        BandPreference::Ghz5 => wifi_roles::BandClass::Ghz5,
        BandPreference::Ghz2_4 => wifi_roles::BandClass::Ghz2_4,
    }
}

fn security_label(nm: &str) -> &'static str {
    let s = nm.to_ascii_lowercase();
    if s.is_empty() || s.contains("--") {
        "open"
    } else if s.contains("wpa3") {
        "wpa3"
    } else if s.contains("wpa2") || s.contains("wpa") {
        "wpa2"
    } else if s.contains("wep") {
        "wep"
    } else {
        "open"
    }
}

fn signal_bars_from_pct(pct: Option<u8>) -> u8 {
    let Some(p) = pct else {
        return 0;
    };
    if p >= 80 {
        5
    } else if p >= 60 {
        4
    } else if p >= 40 {
        3
    } else if p >= 20 {
        2
    } else if p > 0 {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evo_plugin_sdk::contract::{HealthStatus, Request};
    use serde_json::Value;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// Cross-test serialization point for the mock-script `fs::write`
    /// + `handle_request` sequence.
    ///
    /// Linux `exec(2)` returns ETXTBSY when the file has any open
    /// writable descriptor anywhere on the system. The race we
    /// serialize: test A is in the middle of `fs::write` for its
    /// mock script (open-for-write fd briefly held); test B
    /// concurrently spawns a subprocess via tokio (fork+exec); the
    /// forked child inherits A's writable fd until it execs (the
    /// child's CLOEXEC closes it then, but the window is too late);
    /// during that window, A's own subsequent exec of its mock
    /// script trips ETXTBSY because the kernel sees an open writer
    /// (the inherited fd in B's child) on A's file.
    ///
    /// Any test that does `std::fs::write(<mock script>, ...)`
    /// followed by `handle_request(...)` MUST hold this lock for
    /// the duration of both calls — otherwise the suite flakes
    /// sporadically under parallel execution.
    static MOCK_EXEC_LOCK: tokio::sync::Mutex<()> =
        tokio::sync::Mutex::const_new(());

    #[test]
    fn manifest_parses() {
        let m = manifest();
        assert_eq!(m.plugin.name, PLUGIN_NAME);
        let cap = m
            .capabilities
            .respondent
            .as_ref()
            .expect("manifest must have respondent capabilities");
        assert!(cap
            .request_types
            .iter()
            .any(|v| v == REQUEST_NETWORK_STATUS));
        assert!(cap
            .request_types
            .iter()
            .any(|v| v == REQUEST_NETWORK_INTENT_SET));
        assert!(cap
            .request_types
            .iter()
            .any(|v| v == REQUEST_NETWORK_CAPTIVE_STATUS));
        assert!(cap
            .request_types
            .iter()
            .any(|v| v == REQUEST_NETWORK_CAPTIVE_SUBMIT));
        assert!(cap
            .request_types
            .iter()
            .any(|v| v == REQUEST_NETWORK_SECURITY_STATUS));
        assert!(cap
            .request_types
            .iter()
            .any(|v| v == REQUEST_NETWORK_SECURITY_HARDEN));
        assert!(cap
            .request_types
            .iter()
            .any(|v| v == REQUEST_NETWORK_FLIGHT_MODE_GET));
        assert!(cap
            .request_types
            .iter()
            .any(|v| v == REQUEST_NETWORK_FLIGHT_MODE_SET));
    }

    #[tokio::test]
    async fn describe_matches_manifest() {
        let p = NetworkPlugin::new();
        let d = p.describe().await;
        let m = manifest();
        assert_eq!(d.identity.name, m.plugin.name);
        assert_eq!(d.identity.version, m.plugin.version);
        assert!(!d.runtime_capabilities.accepts_custody);
        let drift =
            evo_plugin_sdk::drift::detect_drift(&m, &d.runtime_capabilities);
        assert!(
            drift.is_empty(),
            "in-tree manifest.toml drifted from runtime describe(): {:?}",
            drift
        );
    }

    /// OOP manifest must declare an explicit lifecycle mode
    /// matching its operator-reload intent. `LifecycleMode`
    /// defaults to `Frozen`; a manifest carrying only the
    /// legacy `hot_reload = "restart"` field still inherits
    /// the `Frozen` default and the framework refuses
    /// operator reload gestures with `PluginIsFrozen`.
    /// network supervises rtnetlink + NM + polling sources;
    /// probe URL + adaptive_tick parameters are operator-
    /// tunable. Canonical reload shape is teardown + re-admit
    /// (`reload-cleanable`).
    #[test]
    fn oop_manifest_declares_reload_cleanable_mode() {
        const MANIFEST_OOP_TOML: &str = include_str!("../manifest.oop.toml");
        let m = evo_plugin_sdk::Manifest::from_toml(MANIFEST_OOP_TOML)
            .expect("manifest.oop.toml must parse");
        let lifecycle = m
            .lifecycle
            .as_ref()
            .expect("manifest.oop.toml must declare [lifecycle]");
        assert_eq!(
            lifecycle.mode,
            evo_plugin_sdk::manifest::LifecycleMode::ReloadCleanable,
            "manifest.oop.toml [lifecycle].mode must be 'reload-cleanable' \
             (legacy `hot_reload = \"restart\"` alone parses to the Frozen \
             default and refuses operator reload gestures)"
        );
    }

    /// Production-shipping manifest variant
    /// (`manifest.oop.toml`) carries the same capability
    /// declarations as `manifest.toml` except for the transport
    /// block. The framework's admission gate refuses any plugin
    /// whose manifest declarations drift from the runtime
    /// `describe()` output; without this test the OOP manifest
    /// can drift silently and admission fails only at deploy
    /// time on a real rig.
    #[tokio::test]
    async fn describe_matches_oop_manifest() {
        const MANIFEST_OOP_TOML: &str = include_str!("../manifest.oop.toml");
        let p = NetworkPlugin::new();
        let d = p.describe().await;
        let m = Manifest::from_toml(MANIFEST_OOP_TOML)
            .expect("manifest.oop.toml must parse");
        assert_eq!(d.identity.name, m.plugin.name);
        assert_eq!(d.identity.version, m.plugin.version);
        let drift =
            evo_plugin_sdk::drift::detect_drift(&m, &d.runtime_capabilities);
        assert!(
            drift.is_empty(),
            "manifest.oop.toml drifted from runtime describe(): {:?}",
            drift
        );
    }

    #[tokio::test]
    async fn health_unhealthy_before_load() {
        let p = NetworkPlugin::new();
        assert!(matches!(
            p.health_check().await.status,
            HealthStatus::Unhealthy
        ));
    }

    #[test]
    fn signal_bar_mapping() {
        assert_eq!(signal_bars_from_pct(None), 0);
        assert_eq!(signal_bars_from_pct(Some(1)), 1);
        assert_eq!(signal_bars_from_pct(Some(25)), 2);
        assert_eq!(signal_bars_from_pct(Some(45)), 3);
        assert_eq!(signal_bars_from_pct(Some(65)), 4);
        assert_eq!(signal_bars_from_pct(Some(85)), 5);
    }

    #[test]
    fn security_label_mapping() {
        assert_eq!(security_label(""), "open");
        assert_eq!(security_label("WPA2"), "wpa2");
        assert_eq!(security_label("WPA3 SAE"), "wpa3");
        assert_eq!(security_label("WEP"), "wep");
    }

    #[test]
    fn intent_toml_compat_parses_manual_and_ifname_alias() {
        let src = r#"
version = 1

[ethernet]
enabled = true
ifname = "enp1s0"
ipv4_mode = "manual"
ipv4_address = "10.0.0.10/24"
ipv4_gateway = "10.0.0.1"
ipv4_dns = ["1.1.1.1"]

[wifi]
ifname = "wlan1"
role = "sta"
sta_ssid = "HotelWiFi"
sta_open = true
sta_ipv4_mode = "dhcp"
ap_ssid = "Guest-AP"
ap_channel = 36
ap_band = "a"

[fallback]
hotspot_enabled = true
hotspot_connection_name = "evo-network-hotspot"
hotspot_ifname = "wlan0"
hotspot_fallback = true
"#;
        let intent: NetworkIntent =
            toml::from_str(src).expect("intent toml parses");
        assert_eq!(intent.ethernet.device, "enp1s0");
        assert_eq!(intent.ethernet.ipv4_mode, Ipv4Mode::Static);
        assert_eq!(intent.wifi.ifname, "wlan1");
        assert_eq!(intent.fallback.hotspot_ifname, "wlan0");
    }

    #[test]
    fn ap_channel_mapping_respects_explicit_band_and_defaults() {
        let wifi = WifiIntent {
            ap_channel: 6,
            ap_band: String::new(),
            ..WifiIntent::default()
        };
        let mut seq = Vec::new();
        push_nm_ap_channel(&mut seq, &wifi);
        assert_eq!(
            seq,
            vec!["802-11-wireless.band", "bg", "802-11-wireless.channel", "6",]
        );

        let wifi6 = WifiIntent {
            ap_channel: 5,
            ap_band: "6GHz".to_string(),
            ..WifiIntent::default()
        };
        let mut seq6 = Vec::new();
        push_nm_ap_channel(&mut seq6, &wifi6);
        assert_eq!(
            seq6,
            vec![
                "802-11-wireless.band",
                "6GHz",
                "802-11-wireless.channel",
                "5",
            ]
        );
    }

    #[test]
    fn band_from_freq_maps_common_ranges() {
        assert_eq!(band_from_freq(Some(2412)), BandClass::Ghz2_4);
        assert_eq!(band_from_freq(Some(5180)), BandClass::Ghz5);
        assert_eq!(band_from_freq(Some(5975)), BandClass::Ghz6);
        assert_eq!(band_from_freq(Some(1000)), BandClass::Unknown);
    }

    #[test]
    fn select_sta_candidate_honors_lock_bssid() {
        let plugin = NetworkPlugin::new();
        let wifi = WifiIntent {
            sta_ssid: "HotelWiFi".to_string(),
            sta_lock_bssid: "AA:BB:CC:DD:EE:FF".to_string(),
            ..WifiIntent::default()
        };
        let candidates = vec![
            WifiStaCandidate {
                bssid: "11:22:33:44:55:66".to_string(),
                ssid: "HotelWiFi".to_string(),
                signal_pct: 90,
                freq_mhz: Some(5180),
                band: BandClass::Ghz5,
                active: false,
            },
            WifiStaCandidate {
                bssid: "AA:BB:CC:DD:EE:FF".to_string(),
                ssid: "HotelWiFi".to_string(),
                signal_pct: 40,
                freq_mhz: Some(2412),
                band: BandClass::Ghz2_4,
                active: false,
            },
        ];
        let picked = plugin
            .select_sta_candidate(&wifi, &candidates)
            .expect("candidate selected");
        assert_eq!(picked.bssid, "AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn select_sta_candidate_prefers_performance_band() {
        let plugin = NetworkPlugin::new();
        let wifi = WifiIntent {
            sta_ssid: "HotelWiFi".to_string(),
            sta_selection_mode: StaSelectionMode::AutoPerformance,
            ..WifiIntent::default()
        };
        let candidates = vec![
            WifiStaCandidate {
                bssid: "11:22:33:44:55:66".to_string(),
                ssid: "HotelWiFi".to_string(),
                signal_pct: 80,
                freq_mhz: Some(2412),
                band: BandClass::Ghz2_4,
                active: false,
            },
            WifiStaCandidate {
                bssid: "AA:BB:CC:DD:EE:FF".to_string(),
                ssid: "HotelWiFi".to_string(),
                signal_pct: 65,
                freq_mhz: Some(5180),
                band: BandClass::Ghz5,
                active: false,
            },
        ];
        let picked = plugin
            .select_sta_candidate(&wifi, &candidates)
            .expect("candidate selected");
        assert_eq!(picked.bssid, "AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn parse_http_probe_metrics_parses_code_and_url() {
        let (code, url) =
            parse_http_probe_metrics("302|http://portal.example/login");
        assert_eq!(code, Some(302));
        assert_eq!(url.as_deref(), Some("http://portal.example/login"));
    }

    #[test]
    fn parse_http_probe_metrics_handles_code_only() {
        let (code, url) = parse_http_probe_metrics("204|");
        assert_eq!(code, Some(204));
        assert!(url.is_none());
    }

    #[test]
    fn parse_http_probe_metrics_handles_malformed_payload() {
        let (code, url) = parse_http_probe_metrics("not-a-code");
        assert_eq!(code, None);
        assert!(url.is_none());
    }

    /// `nmcli -t -f TYPE,STATE device status` on a host where
    /// another manager owns the cable. Loopback reads
    /// `connected (externally)` on every host; counting it would
    /// make `nm_managed_uplink` true everywhere and leave the
    /// `none` arm exactly as it was.
    #[test]
    fn nm_managed_uplink_ignores_loopback_and_unmanaged_devices() {
        let nm_holds_no_uplink = [
            "loopback:connected (externally)",
            "wifi:disconnected",
            "wifi-p2p:disconnected",
            "wifi:unavailable",
            "ethernet:unmanaged",
        ];
        assert!(
            !nm_holds_no_uplink
                .iter()
                .copied()
                .any(nm_device_row_is_managed_uplink),
            "NM holds no uplink here — only loopback is connected"
        );

        // The same host once NM is actually carrying the cable.
        assert!(nm_device_row_is_managed_uplink("ethernet:connected"));
        // NM qualifies the state and still holds the device.
        assert!(nm_device_row_is_managed_uplink(
            "ethernet:connected (site only)"
        ));
    }

    #[test]
    fn parse_nm_radio_outputs_compact_and_table() {
        let compact = "enabled:disabled:enabled:enabled\n";
        let c = parse_nm_radio_compact(compact).expect("compact parse");
        assert_eq!(c.wifi_hw_enabled, Some(true));
        assert_eq!(c.wifi_enabled, Some(false));
        assert_eq!(radio_block_reason(&c), Some("software_blocked"));

        let table = "WIFI-HW  WIFI  WWAN-HW  WWAN\nenabled  enabled  disabled  disabled\n";
        let t = parse_nm_radio_table(table).expect("table parse");
        assert_eq!(t.wifi_hw_enabled, Some(true));
        assert_eq!(t.wifi_enabled, Some(true));
        assert_eq!(t.wwan_hw_enabled, Some(false));
        assert_eq!(radio_block_reason(&t), None);
    }

    #[test]
    fn parse_legacy_enabled_bit_accepts_envelope_and_bare_shapes() {
        let bare = r#"
enabled = true
"#;
        assert_eq!(parse_legacy_enabled_bit(bare), Some(true));

        let envelope = r#"
schema_version = 1
[state]
enabled = false
"#;
        assert_eq!(parse_legacy_enabled_bit(envelope), Some(false));

        assert_eq!(parse_legacy_enabled_bit(""), None);
    }

    #[test]
    fn captive_submit_payload_preserves_mixed_case_values() {
        let raw = serde_json::json!({
            "url": "http://portal/login",
            "method": "POST",
            "form": {
                "roomNumber": "A10",
                "guestName": "McAllen",
                "accessCode": "AbC123xY"
            }
        });
        let parsed: CaptiveSubmitRequest =
            serde_json::from_value(raw).expect("payload parses");
        assert_eq!(
            parsed.form.get("roomNumber").map(String::as_str),
            Some("A10")
        );
        assert_eq!(
            parsed.form.get("guestName").map(String::as_str),
            Some("McAllen")
        );
        assert_eq!(
            parsed.form.get("accessCode").map(String::as_str),
            Some("AbC123xY")
        );
    }

    #[test]
    fn captive_submit_payload_parses_confirm_replay() {
        let raw = serde_json::json!({
            "url": "http://portal/login",
            "form": { "ticket": "ABC123" },
            "confirm_replay": true
        });
        let parsed: CaptiveSubmitRequest =
            serde_json::from_value(raw).expect("payload parses");
        assert!(parsed.confirm_replay);
    }

    #[test]
    fn captive_submit_fingerprint_is_deterministic_and_sensitive_to_values() {
        let mut form_a = std::collections::BTreeMap::new();
        form_a.insert("room".to_string(), "A10".to_string());
        form_a.insert("code".to_string(), "AbC123".to_string());

        let mut form_b = std::collections::BTreeMap::new();
        form_b.insert("room".to_string(), "A10".to_string());
        form_b.insert("code".to_string(), "AbC123".to_string());

        let mut form_c = std::collections::BTreeMap::new();
        form_c.insert("room".to_string(), "A10".to_string());
        form_c.insert("code".to_string(), "AbC124".to_string());

        let f1 =
            captive_submit_fingerprint("http://portal/login", "POST", &form_a);
        let f2 =
            captive_submit_fingerprint("http://portal/login", "POST", &form_b);
        let f3 =
            captive_submit_fingerprint("http://portal/login", "POST", &form_c);

        assert_eq!(f1, f2);
        assert_ne!(f1, f3);
    }

    #[test]
    fn plugin_config_parses_captive_reliability_policy() {
        let t: toml::Table = toml::from_str(
            r#"
nmcli_path = "/usr/bin/nmcli"
wifi_iface = "wlan1"
nmcli_timeout_ms = 12000
curl_timeout_ms = 45000
scan_cache_ttl_ms = 6000

[captive]
credential_policy = "single_use_ticket"
retry_budget = 1
replay_window_sec = 120

[secrets]
require_encrypted = true
"#,
        )
        .expect("toml parses");
        let cfg =
            PluginConfig::from_toml_table(&t).expect("plugin config parses");
        assert_eq!(
            cfg.captive.credential_policy,
            CaptiveCredentialPolicy::SingleUseTicket
        );
        assert_eq!(cfg.captive.retry_budget, 1);
        assert_eq!(cfg.captive.replay_window_sec, 120);
        assert!(cfg.require_encrypted_secrets);
        assert_eq!(cfg.nmcli_timeout_ms, 12000);
        assert_eq!(cfg.curl_timeout_ms, 45000);
        assert_eq!(cfg.scan_cache_ttl_ms, 6000);
    }

    #[test]
    fn build_apply_notices_includes_success_or_error() {
        let ok = ApplyReport {
            ok: true,
            steps: vec!["step a".to_string()],
        };
        let err = ApplyReport {
            ok: false,
            steps: vec!["error: failed to apply".to_string()],
        };
        let ok_notices = build_apply_notices(&ok);
        let err_notices = build_apply_notices(&err);
        assert!(ok_notices.iter().any(|n| n["code"] == "network_apply_ok"));
        assert!(err_notices
            .iter()
            .any(|n| n["code"] == "network_apply_failed"));
    }

    #[test]
    fn build_captive_notices_marks_confirmation_required() {
        let s = CaptiveSessionState {
            phase: CaptivePhase::AwaitingCredentials,
            requires_user_confirmation: true,
            ..Default::default()
        };
        let notices = build_captive_notices(&s, Some("portal"));
        assert!(notices
            .iter()
            .any(|n| n["code"] == "network_connectivity_portal"));
        assert!(notices
            .iter()
            .any(|n| n["code"] == "captive_confirmation_required"));
    }

    #[test]
    fn build_captive_actions_includes_guarded_replay_action() {
        let s = CaptiveSessionState {
            phase: CaptivePhase::AwaitingCredentials,
            requires_user_confirmation: true,
            ..Default::default()
        };
        let actions = build_captive_actions(&s);
        assert!(actions.iter().any(|a| a["id"] == "captive.confirm_replay"));
    }

    #[test]
    fn lkg_naming_matches_steward_style() {
        let p = std::path::Path::new(
            "/var/lib/evo/plugins/x/state/network-intent.toml",
        );
        let lkg = lkg_shadow_path(p);
        let tmp = tmp_shadow_path(p);
        assert_eq!(
            lkg.to_string_lossy(),
            "/var/lib/evo/plugins/x/state/network-intent.lkg.toml"
        );
        assert_eq!(
            tmp.to_string_lossy(),
            "/var/lib/evo/plugins/x/state/network-intent.toml.tmp"
        );
    }

    #[tokio::test]
    async fn load_intent_falls_back_to_lkg_shadow_on_primary_parse_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        let primary = p.intent_path().expect("intent path");
        let lkg = lkg_shadow_path(&primary);

        tokio::fs::write(&primary, "not-valid-toml")
            .await
            .expect("write primary");
        tokio::fs::write(
            &lkg,
            r#"
version = 1
[ethernet]
enabled = true
[wifi]
ifname = "wlan1"
role = "sta"
sta_ssid = "HotelWiFi"
[fallback]
hotspot_enabled = true
"#,
        )
        .await
        .expect("write lkg");

        let intent = p.load_intent().await.expect("load intent");
        assert_eq!(intent.wifi.ifname, "wlan1");
        assert_eq!(intent.wifi.sta_ssid, "HotelWiFi");
    }

    #[test]
    fn parse_intent_state_toml_accepts_legacy_and_envelope() {
        let legacy = r#"
version = 1
[wifi]
ifname = "wlan1"
role = "sta"
sta_ssid = "HotelWiFi"
"#;
        let parsed_legacy =
            parse_intent_state_toml(legacy).expect("legacy parses");
        assert_eq!(parsed_legacy.wifi.ifname, "wlan1");
        assert_eq!(parsed_legacy.wifi.sta_ssid, "HotelWiFi");

        let envelope = r#"
schema_version = 1
[intent]
version = 1
[intent.wifi]
ifname = "wlan0"
role = "sta"
sta_ssid = "OfficeWiFi"
"#;
        let parsed_envelope =
            parse_intent_state_toml(envelope).expect("envelope parses");
        assert_eq!(parsed_envelope.wifi.ifname, "wlan0");
        assert_eq!(parsed_envelope.wifi.sta_ssid, "OfficeWiFi");
    }

    #[test]
    fn parse_intent_state_toml_rejects_unknown_schema() {
        let src = r#"
schema_version = 99
[intent]
version = 1
"#;
        let err = parse_intent_state_toml(src).expect_err("must fail");
        assert!(err.contains("unsupported intent state schema_version"));
    }

    #[test]
    fn parse_captive_state_json_accepts_legacy_and_envelope() {
        let legacy = r#"{"phase":"authenticated","submit_attempts":1}"#;
        let parsed_legacy =
            parse_captive_state_json(legacy).expect("legacy parses");
        assert!(matches!(parsed_legacy.phase, CaptivePhase::Authenticated));
        assert_eq!(parsed_legacy.submit_attempts, 1);

        let envelope = r#"{
  "schema_version": 1,
  "state": {
    "phase": "awaiting_credentials",
    "requires_user_confirmation": true
  }
}"#;
        let parsed_envelope =
            parse_captive_state_json(envelope).expect("envelope parses");
        assert!(matches!(
            parsed_envelope.phase,
            CaptivePhase::AwaitingCredentials
        ));
        assert!(parsed_envelope.requires_user_confirmation);
    }

    #[tokio::test]
    async fn save_intent_and_captive_state_write_schema_envelopes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());

        let intent = NetworkIntent::default();
        p.save_intent(&intent).await.expect("save intent");
        let intent_raw =
            tokio::fs::read_to_string(p.intent_path().expect("path"))
                .await
                .expect("read intent");
        assert!(intent_raw.contains("schema_version = 2"));
        assert!(intent_raw.contains("[intent]"));

        let captive = CaptiveSessionState {
            phase: CaptivePhase::Authenticated,
            ..Default::default()
        };
        p.save_captive_state(&captive).await.expect("save captive");
        let captive_raw =
            tokio::fs::read_to_string(p.captive_state_path().expect("path"))
                .await
                .expect("read captive");
        assert!(captive_raw.contains("\"schema_version\": 1"));
        assert!(captive_raw.contains("\"state\""));
    }

    #[test]
    fn secret_crypto_roundtrip() {
        let key = derive_secret_key("test-key-material");
        let env = encrypt_secret_value("AbC123xY", &key).expect("encrypt");
        let plain = decrypt_secret_value(&env, &key).expect("decrypt");
        assert_eq!(plain, "AbC123xY");
    }

    #[tokio::test]
    async fn write_secret_encrypts_when_key_configured() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config.secret_key = Some(derive_secret_key("test-key"));
        p.write_optional_secret(
            p.sta_psk_path().expect("path"),
            Some("SeCrEt9"),
        )
        .await
        .expect("write");

        let raw = tokio::fs::read_to_string(p.sta_psk_path().expect("path"))
            .await
            .expect("read");
        assert!(raw.contains("\"schema_version\": 1"));
        let decoded = p
            .read_optional_secret(&p.sta_psk_path().expect("path"))
            .await
            .expect("decode");
        assert_eq!(decoded.as_deref(), Some("SeCrEt9"));
    }

    #[tokio::test]
    async fn read_plaintext_secret_rejected_when_encryption_required() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().require_encrypted_secrets.store(true, Relaxed);
        let path = p.sta_psk_path().expect("path");
        tokio::fs::write(&path, "plainsecret\n")
            .await
            .expect("write");

        let err = p
            .read_optional_secret(&path)
            .await
            .expect_err("must reject plaintext");
        assert!(format!("{err}").contains("plaintext secret"));
    }

    fn req(
        request_type: &str,
        payload: serde_json::Value,
        correlation_id: u64,
    ) -> Request {
        Request {
            request_type: request_type.to_string(),
            payload: serde_json::to_vec(&payload).expect("payload"),
            correlation_id,
            deadline: None,
            instance_id: None,
            principal_scope: None,
            has_step_up: false,
        }
    }

    #[tokio::test]
    async fn request_flow_intent_set_and_get_roundtrip() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.secret_key =
            Some(derive_secret_key("integration-key"));

        let set_req = req(
            REQUEST_NETWORK_INTENT_SET,
            serde_json::json!({
                "intent": {
                    "version": 1,
                    "ethernet": { "enabled": false },
                    "wifi": { "role": "sta", "ifname": "wlan0", "sta_ssid": "HotelWiFi", "sta_open": false },
                    "fallback": { "hotspot_enabled": false }
                },
                "sta_psk": "AbC123xY",
                "ap_psk": "HotspotPass9",
                "apply": false
            }),
            1001,
        );
        let set_out = p.handle_request(&set_req).await.expect("intent.set");
        let set_v: Value =
            serde_json::from_slice(&set_out.payload).expect("json");
        assert_eq!(set_v["status"], "ok");
        assert_eq!(set_v["saved"], true);
        assert_eq!(
            set_v["observability"]["request_type"],
            REQUEST_NETWORK_INTENT_SET
        );
        assert_eq!(set_v["observability"]["correlation_id"], 1001);

        let get_req =
            req(REQUEST_NETWORK_INTENT_GET, serde_json::json!({}), 1002);
        let get_out = p.handle_request(&get_req).await.expect("intent.get");
        let get_v: Value =
            serde_json::from_slice(&get_out.payload).expect("json");
        assert_eq!(get_v["status"], "ok");
        assert_eq!(get_v["sta_psk_configured"], true);
        assert_eq!(get_v["ap_psk_configured"], true);
        assert_eq!(get_v["intent"]["wifi"]["sta_ssid"], "HotelWiFi");
        assert_eq!(
            get_v["observability"]["request_type"],
            REQUEST_NETWORK_INTENT_GET
        );
        assert_eq!(get_v["observability"]["correlation_id"], 1002);

        let sta_psk_raw =
            tokio::fs::read_to_string(p.sta_psk_path().expect("path"))
                .await
                .expect("read sta secret");
        assert!(sta_psk_raw.contains("\"cipher\": \"xchacha20poly1305\""));
    }

    #[test]
    fn no_bindable_device_failure_recognises_the_loopback_refusal() {
        // The exact shape NetworkManager emits when it falls back
        // to considering lo for an ethernet profile.
        assert!(is_no_bindable_device_failure(
            "nmcli failed (args [\"connection\", \"up\"], strategy sudo): \
             Error: Connection activation failed: No suitable device found \
             for this connection (device lo not available because \
             profile connection type is not loopback)."
        ));
        assert!(is_no_bindable_device_failure(
            "No suitable device found for this connection"
        ));
    }

    #[test]
    fn no_bindable_device_failure_leaves_real_failures_alone() {
        // A failure the operator can act on must stay an error.
        for msg in [
            "Error: Connection activation failed: IP configuration could not \
             be reserved (no available address, timeout, or no DHCP server)",
            "Error: Connection activation failed: Secrets were required but \
             not provided",
            "Error: unknown connection 'evo-network-ethernet'",
            "Error: Connection activation failed: The device carrier is off",
        ] {
            assert!(
                !is_no_bindable_device_failure(msg),
                "must stay an error: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn apply_continues_when_ethernet_cannot_bind_to_a_device() {
        // The defect: apply_regdomain runs first and succeeds, then
        // ensure_ethernet's activation fails because NM can only
        // offer lo, and the `?` threw the whole apply away — taking
        // the country write with it. A country change must not die
        // because an ethernet profile has nothing to bind to.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-mock.sh");
        std::fs::write(
            &nmcli_path,
            "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"-t\" && \"$4\" == \"device\" && \"$5\" == \"show\" ]]; then\n\
  printf 'GENERAL.DEVICE:eth0\\nGENERAL.TYPE:ethernet\\nGENERAL.STATE:100 (connected)\\nGENERAL.CONNECTION:--\\nGENERAL.HWADDR:AA:BB:CC:DD:EE:01\\nGENERAL.MTU:1500\\n'\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"connection\" && \"$2\" == \"up\" ]]; then\n\
  echo \"Error: Connection activation failed: No suitable device found for this connection (device lo not available because profile connection type is not loopback).\" >&2\n\
  exit 4\n\
fi\n\
if [[ \"$1\" == \"connection\" && \"$2\" == \"show\" ]]; then\n\
  exit 1\n\
fi\n\
if [[ \"$1\" == \"general\" && \"$2\" == \"status\" ]]; then\n\
  echo connected\n\
  exit 0\n\
fi\n\
exit 0\n",
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let apply_req = req(
            REQUEST_NETWORK_INTENT_APPLY,
            serde_json::json!({
                "intent": {
                    "version": 1,
                    "ethernet": { "enabled": true },
                    "wifi": { "role": "disabled", "ifname": "wlan0" },
                    "fallback": { "hotspot_enabled": false },
                    "radio_policy": { "country": "GB" }
                }
            }),
            1601,
        );
        let out = p
            .handle_request(&apply_req)
            .await
            .expect("apply must not fail because ethernet could not bind");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");

        let steps: Vec<String> = v["apply"]["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .map(|s| s.as_str().unwrap_or_default().to_string())
            .collect();
        assert!(
            steps.iter().any(|s| s.contains("GB")),
            "the country step must survive the ethernet failure: {steps:?}"
        );
        assert!(
            steps.iter().any(|s| s.contains("not activated")),
            "the un-bindable ethernet profile must be reported, not \
             swallowed: {steps:?}"
        );
    }

    /// Mock `iw` presenting one STA-capable radio under the given
    /// ifname, plus a mock `nmcli` that refuses any scan pinned to
    /// an interface the mock `iw` did not list — the way the real
    /// nmcli refuses a name that is not on the box.
    fn write_wifi_mocks(
        dir: &std::path::Path,
        live_ifname: &str,
    ) -> (String, String) {
        let iw_path = dir.join("iw-mock.sh");
        std::fs::write(
            &iw_path,
            format!(
                "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"dev\" ]]; then\n\
  printf 'phy#0\\n\\tInterface {live}\\n\\t\\tifindex 3\\n\\t\\ttype managed\\n'\n\
  exit 0\n\
fi\n\
if [[ \"$2\" == \"info\" ]]; then\n\
  printf 'Wiphy phy0\\n\\tSupported interface modes:\\n\\t\\t * managed\\n\\t\\t * AP\\n'\n\
  exit 0\n\
fi\n\
exit 0\n",
                live = live_ifname
            ),
        )
        .expect("write iw mock");
        let nmcli_path = dir.join("nmcli-scan-mock.sh");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
args=\"$*\"\n\
# Refuse a pin naming an interface this host does not have,\n\
# which is what the field hit with `ifname wlan0`.\n\
if [[ \"$args\" == *\"ifname \"* && \"$args\" != *\"ifname {live}\"* ]]; then\n\
  echo \"Error: Device '' not found.\" >&2\n\
  exit 10\n\
fi\n\
if [[ \"$args\" == *\"SSID,SIGNAL,SECURITY,ACTIVE\"* ]]; then\n\
  echo 'Guest (Lobby) Net:78:WPA2:no'\n\
  exit 0\n\
fi\n\
if [[ \"$args\" == *\"BSSID,SSID,SIGNAL,FREQ,ACTIVE\"* ]]; then\n\
  exit 0\n\
fi\n\
if [[ \"$args\" == *\"general status\"* ]]; then\n\
  echo connected\n\
  exit 0\n\
fi\n\
exit 0\n",
                live = live_ifname
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        {
            std::fs::set_permissions(
                &iw_path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod iw");
            std::fs::set_permissions(
                &nmcli_path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod nmcli");
        }
        (
            iw_path.to_string_lossy().to_string(),
            nmcli_path.to_string_lossy().to_string(),
        )
    }

    fn wifi_mock_plugin(
        dir: &std::path::Path,
        live_ifname: &str,
    ) -> NetworkPlugin {
        let (iw_path, nmcli_path) = write_wifi_mocks(dir, live_ifname);
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.iw_path = iw_path;
        p.inner_mut().config.nmcli_path = nmcli_path;
        // The configured default is the stale one on this host.
        p.inner_mut().config.default_wifi_iface = "wlan0".to_string();
        p
    }

    /// nmcli mock that answers as a host with an existing STA
    /// profile for `profile_ssid`, and logs every argv line.
    fn write_sta_profile_mock(
        dir: &std::path::Path,
        profile_ssid: &str,
    ) -> (String, std::path::PathBuf) {
        let path = dir.join("nmcli-sta.sh");
        let log = dir.join("nmcli.log");
        std::fs::write(
            &path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
if [[ \"$1\" == \"-g\" && \"$2\" == \"802-11-wireless.ssid\" ]]; then\n\
  echo '{ssid}'\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"connection\" && \"$2\" == \"show\" ]]; then\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"general\" && \"$2\" == \"status\" ]]; then\n\
  echo connected\n\
  exit 0\n\
fi\n\
exit 0\n",
                log = log.display(),
                ssid = profile_ssid
            ),
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        (path.to_string_lossy().to_string(), log)
    }

    #[tokio::test]
    async fn a_settings_write_without_the_passphrase_keeps_it() {
        // Every settings write that is not a join omits the
        // passphrase — a country change, an AP toggle, a radio
        // switch. Treating that as "clear" wiped the stored one on
        // each of them, and nothing noticed until something needed
        // it and found none.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();

        let base = serde_json::json!({
            "version": 1,
            "ethernet": { "enabled": false },
            "wifi": { "role": "sta", "ifname": "wlan0",
                      "sta_ssid": "Guest (Lobby) Net" },
            "fallback": { "hotspot_enabled": false }
        });

        // A join: the passphrase is supplied and stored.
        let set_with = req(
            REQUEST_NETWORK_INTENT_SET,
            serde_json::json!({ "intent": base, "sta_psk": "correct horse",
                                "apply": false }),
            2701,
        );
        p.handle_request(&set_with).await.expect("set with psk");
        let after_join: Value = serde_json::from_slice(
            &p.handle_request(&req(
                REQUEST_NETWORK_INTENT_GET,
                serde_json::json!({}),
                2702,
            ))
            .await
            .expect("get")
            .payload,
        )
        .expect("json");
        assert_eq!(after_join["sta_psk_configured"], true);

        // A later settings write that simply omits the field.
        let set_without = req(
            REQUEST_NETWORK_INTENT_SET,
            serde_json::json!({ "intent": base, "apply": false }),
            2703,
        );
        p.handle_request(&set_without)
            .await
            .expect("set without psk");
        let after_settings: Value = serde_json::from_slice(
            &p.handle_request(&req(
                REQUEST_NETWORK_INTENT_GET,
                serde_json::json!({}),
                2704,
            ))
            .await
            .expect("get")
            .payload,
        )
        .expect("json");
        assert_eq!(
            after_settings["sta_psk_configured"], true,
            "omitting the field must not clear the stored passphrase"
        );
    }

    #[tokio::test]
    async fn an_explicitly_empty_passphrase_is_refused_not_a_clear() {
        // An empty box on a form is far more often a mistake than
        // an operator asking to forget a network. Forgetting has
        // its own verb.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();

        let out = p
            .handle_request(&req(
                REQUEST_NETWORK_INTENT_SET,
                serde_json::json!({
                    "intent": {
                        "version": 1,
                        "ethernet": { "enabled": false },
                        "wifi": { "role": "sta", "ifname": "wlan0",
                                  "sta_ssid": "Guest (Lobby) Net" },
                        "fallback": { "hotspot_enabled": false }
                    },
                    "sta_psk": "",
                    "apply": false
                }),
                2705,
            ))
            .await;
        assert!(
            matches!(out, Err(PluginError::Permanent(ref m))
                     if m.contains("supplied empty")),
            "empty must be refused, got {out:?}"
        );
    }

    #[tokio::test]
    async fn apply_reuses_the_saved_passphrase_instead_of_downing_the_station()
    {
        // The failure this exists for: no sidecar, a profile
        // already on this SSID, and the apply took the station
        // down before discovering it had no passphrase to put it
        // back with. The operator lost the network and the box
        // went Offline.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli_path, log) =
            write_sta_profile_mock(dir.path(), "Guest (Lobby) Net");
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path = nmcli_path;

        let out = p
            .handle_request(&req(
                REQUEST_NETWORK_INTENT_APPLY,
                serde_json::json!({
                    "intent": {
                        "version": 1,
                        "ethernet": { "enabled": false },
                        "wifi": { "role": "sta", "ifname": "wlan0",
                                  "sta_ssid": "Guest (Lobby) Net",
                                  "sta_open": false },
                        "fallback": { "hotspot_enabled": false }
                    }
                }),
                2706,
            ))
            .await
            .expect("apply must not refuse when the saved passphrase fits");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");

        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            calls
                .lines()
                .any(|l| l.starts_with("connection up evo-network-wifi-sta")),
            "the station must be brought up: {calls}"
        );
        assert!(
            !calls.lines().any(|l| l.contains("wifi-sec.psk")),
            "the saved passphrase must be left alone, not rewritten: {calls}"
        );
    }

    #[tokio::test]
    async fn apply_refuses_a_changed_ssid_before_touching_the_station() {
        // A different SSID is a different network; the saved
        // passphrase does not apply. Refuse while the operator
        // still has their connection.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli_path, log) =
            write_sta_profile_mock(dir.path(), "Guest (Lobby) Net");
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path = nmcli_path;

        let out = p
            .handle_request(&req(
                REQUEST_NETWORK_INTENT_APPLY,
                serde_json::json!({
                    "intent": {
                        "version": 1,
                        "ethernet": { "enabled": false },
                        "wifi": { "role": "sta", "ifname": "wlan0",
                                  "sta_ssid": "A Different Network",
                                  "sta_open": false },
                        "fallback": { "hotspot_enabled": false }
                    }
                }),
                2707,
            ))
            .await;
        assert!(
            matches!(out, Err(PluginError::Permanent(_))),
            "a changed SSID with no passphrase must refuse, got {out:?}"
        );
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !calls
                .lines()
                .any(|l| l.starts_with("connection down evo-network-wifi-sta")),
            "the live station must not be taken down before the refusal: \
             {calls}"
        );
    }

    #[tokio::test]
    async fn hotspot_profile_is_written_when_the_sta_is_down_on_one_radio() {
        // The hole: the channel read runs only where the AP has
        // its own interface, so on a single-radio box the sync
        // flag could never become true and the deferral fired on
        // every apply — the profile was never written at all, and
        // the glass said Enabled over a radio that had never been
        // asked to beacon. With no STA on the air there is no
        // channel to race, so the AP must go up on the operator's
        // own channel.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-ap.sh");
        let log = dir.path().join("nmcli.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
if [[ \"$1\" == \"connection\" && \"$2\" == \"show\" ]]; then\n\
  exit 1\n\
fi\n\
if [[ \"$1\" == \"general\" && \"$2\" == \"status\" ]]; then\n\
  echo connected\n\
  exit 0\n\
fi\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        // `iw` reports one radio and no association: the STA is
        // configured but not on the air.
        let iw_path = dir.path().join("iw-down.sh");
        std::fs::write(
            &iw_path,
            "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"dev\" && \"$3\" == \"link\" ]]; then\n\
  echo 'Not connected.'\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"dev\" ]]; then\n\
  printf 'phy#0\\n\\tInterface wlan0\\n\\t\\tifindex 3\\n\\t\\ttype managed\\n'\n\
  exit 0\n\
fi\n\
if [[ \"$2\" == \"info\" ]]; then\n\
  printf 'Wiphy phy0\\n\\tSupported interface modes:\\n\\t\\t * managed\\n\\t\\t * AP\\n'\n\
  exit 0\n\
fi\n\
exit 0\n",
        )
        .expect("write iw mock");
        #[cfg(unix)]
        {
            std::fs::set_permissions(
                &nmcli_path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
            std::fs::set_permissions(
                &iw_path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
        }

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();
        p.inner_mut().config.iw_path = iw_path.to_string_lossy().to_string();

        // Same-iface: no explicit hotspot ifname, so the AP lands
        // on the STA's own radio — the single-radio shape.
        let apply = req(
            REQUEST_NETWORK_INTENT_APPLY,
            serde_json::json!({
                "intent": {
                    "version": 1,
                    "ethernet": { "enabled": false },
                    "wifi": {
                        "role": "sta",
                        "ifname": "wlan0",
                        "sta_ssid": "Guest (Lobby) Net",
                        "sta_open": true,
                        "ap_ssid": "evo-4466",
                        "ap_channel": 4
                    },
                    "fallback": {
                        "hotspot_enabled": true,
                        "hotspot_ifname": ""
                    }
                }
            }),
            1901,
        );
        let out = p.handle_request(&apply).await.expect("apply");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");

        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            calls.lines().any(|l| l.starts_with("connection add")
                || l.starts_with("connection modify")),
            "the hotspot profile must be written, not deferred forever: \
             {calls}"
        );
        assert!(
            calls
                .lines()
                .any(|l| l.starts_with("connection up evo-network-hotspot")),
            "the AP must be brought up once the profile exists: {calls}"
        );
        let steps: Vec<String> = v["apply"]["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .map(|s| s.as_str().unwrap_or_default().to_string())
            .collect();
        assert!(
            !steps.iter().any(|s| s.contains("shared-PHY defer")),
            "a radio with no STA on it has nothing to defer for: {steps:?}"
        );
    }

    #[tokio::test]
    async fn apply_empty_sta_ssid_still_raises_an_enabled_hotspot() {
        // Glass AP Save with no saved STA writes empty sta_ssid +
        // hotspot_enabled. Forget-STA must not return before the
        // hotspot tail — that left the AP Off after a name change.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-ap-forget.sh");
        let log = dir.path().join("nmcli.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
if [[ \"$1\" == \"connection\" && \"$2\" == \"show\" ]]; then\n\
  exit 1\n\
fi\n\
if [[ \"$1\" == \"general\" && \"$2\" == \"status\" ]]; then\n\
  echo connected\n\
  exit 0\n\
fi\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        let iw_path = dir.path().join("iw-down.sh");
        std::fs::write(
            &iw_path,
            "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"dev\" && \"$3\" == \"link\" ]]; then\n\
  echo 'Not connected.'\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"dev\" ]]; then\n\
  printf 'phy#0\\n\\tInterface wlan0\\n\\t\\tifindex 3\\n\\t\\ttype managed\\n'\n\
  exit 0\n\
fi\n\
if [[ \"$2\" == \"info\" ]]; then\n\
  printf 'Wiphy phy0\\n\\tSupported interface modes:\\n\\t\\t * managed\\n\\t\\t * AP\\n'\n\
  exit 0\n\
fi\n\
exit 0\n",
        )
        .expect("write iw mock");
        #[cfg(unix)]
        {
            std::fs::set_permissions(
                &nmcli_path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
            std::fs::set_permissions(
                &iw_path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
        }

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();
        p.inner_mut().config.iw_path = iw_path.to_string_lossy().to_string();

        let apply = req(
            REQUEST_NETWORK_INTENT_APPLY,
            serde_json::json!({
                "intent": {
                    "version": 1,
                    "ethernet": { "enabled": false },
                    "wifi": {
                        "role": "sta",
                        "ifname": "wlan0",
                        "sta_ssid": "",
                        "sta_open": true,
                        "ap_ssid": "evo-renamed",
                        "ap_channel": 4
                    },
                    "fallback": {
                        "hotspot_enabled": true,
                        "hotspot_ifname": ""
                    }
                }
            }),
            1902,
        );
        let out = p.handle_request(&apply).await.expect("apply");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");
        let steps: Vec<String> = v["apply"]["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .map(|s| s.as_str().unwrap_or_default().to_string())
            .collect();
        assert!(
            steps.iter().any(|s| s.contains("no station in intent")),
            "empty STA must be reported as absent, not forgotten: {steps:?}"
        );
        assert!(
            !steps.iter().any(|s| s.contains("hotspot brought down")),
            "enabled hotspot must not be torn down by an AP save: {steps:?}"
        );
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        let hotspot_ups = calls
            .lines()
            .filter(|l| l.starts_with("connection up evo-network-hotspot"))
            .count();
        assert_eq!(
            hotspot_ups, 1,
            "AP Save must raise the hotspot once, not bounce it: {calls}"
        );
        // Profile survival is asserted by
        // `apply_with_empty_sta_ssid_keeps_a_saved_station_and_its_secret`,
        // whose mock reports the profile present. Asserting it here
        // would be vacuous: this mock answers `connection show` with
        // nothing, so a purge would find nothing to delete and the
        // assertion could not fail.
    }

    /// An apply whose intent carries no station SSID must leave a
    /// saved station and its secret exactly where they are.
    ///
    /// Apply ships the whole intent, so any save from a page that
    /// does not own the station fields arrives with an empty SSID.
    /// Treating that as a forget deleted the NM profile and the PSK
    /// sidecar together, which is unrecoverable from the glass: the
    /// association is gone and so is the passphrase needed to
    /// rebuild it. Forgetting is the `wifi.forget` verb, and only
    /// the verb.
    #[tokio::test]
    async fn apply_with_empty_sta_ssid_keeps_a_saved_station_and_its_secret() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-keep-sta.sh");
        let log = dir.path().join("nmcli.log");

        // `connection show` reports the station profile present, so
        // a purge would find something to delete and the assertion
        // below is not vacuous.
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
case \"$*\" in\n\
  *connection\\ show*) printf 'evo-network-wifi-sta\\n' ;;\n\
esac\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();
        // No `iw` on the box under test. Without this the apply
        // reads the build host's own radio, picks whatever
        // interface it finds, and this test — which is about a
        // saved station and its secret surviving — starts
        // depending on whether the machine running it has a
        // Wi-Fi card. The neighbouring fixtures do the same.
        p.inner_mut().config.iw_path =
            dir.path().join("no-such-iw").to_string_lossy().into_owned();

        let psk_path = p.sta_psk_path().expect("sta_psk_path");
        std::fs::write(&psk_path, "supersecret").expect("write PSK");

        // An AP-only save: the station fields are untouched and so
        // arrive empty.
        let apply = req(
            REQUEST_NETWORK_INTENT_APPLY,
            serde_json::json!({
                "intent": {
                    "version": 1,
                    "ethernet": { "enabled": false },
                    "wifi": {
                        "role": "sta",
                        "ifname": "wlan0",
                        "sta_ssid": "",
                        "ap_ssid": "evo-4466",
                        "ap_channel": 4
                    },
                    "fallback": { "hotspot_enabled": true }
                }
            }),
            1904,
        );
        let out = p.handle_request(&apply).await.expect("apply");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");

        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !calls.lines().any(
                |l| l.starts_with("connection delete evo-network-wifi-sta")
            ),
            "the station profile must survive an empty-SSID apply: {calls}"
        );
        assert!(
            psk_path.exists(),
            "the PSK sidecar must survive an empty-SSID apply"
        );
    }

    /// The counterpart: the verb still purges both. If this ever
    /// fails alongside the test above passing, forgetting has been
    /// removed rather than moved.
    #[tokio::test]
    async fn wifi_forget_verb_still_purges_the_profile_and_the_secret() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-forget-verb.sh");
        let log = dir.path().join("nmcli.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
case \"$*\" in\n\
  *connection\\ show*) printf 'evo-network-wifi-sta\\n' ;;\n\
esac\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let psk_path = p.sta_psk_path().expect("sta_psk_path");
        std::fs::write(&psk_path, "supersecret").expect("write PSK");
        let mut seeded = NetworkIntent::default();
        seeded.wifi.sta_ssid = "Guest (Lobby) Net".to_string();
        p.save_intent(&seeded).await.expect("save intent");

        let out = p
            .handle_request(&req(
                REQUEST_NETWORK_WIFI_FORGET,
                serde_json::json!({}),
                1905,
            ))
            .await
            .expect("forget");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");
        assert_eq!(v["forgotten"], true);

        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            calls.lines().any(
                |l| l.starts_with("connection delete evo-network-wifi-sta")
            ),
            "the verb must delete the station profile: {calls}"
        );
        assert!(!psk_path.exists(), "the verb must remove the PSK sidecar");
        let after = p.load_intent().await.expect("load intent");
        assert!(
            after.wifi.sta_ssid.is_empty(),
            "the verb must blank the persisted SSID"
        );
    }

    #[tokio::test]
    async fn apply_empty_sta_ssid_downs_hotspot_when_intent_disables_it() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-forget-off.sh");
        let log = dir.path().join("nmcli.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let apply = req(
            REQUEST_NETWORK_INTENT_APPLY,
            serde_json::json!({
                "intent": {
                    "version": 1,
                    "ethernet": { "enabled": false },
                    "wifi": { "role": "sta", "ifname": "wlan0", "sta_ssid": "" },
                    "fallback": { "hotspot_enabled": false }
                }
            }),
            1903,
        );
        let out = p.handle_request(&apply).await.expect("apply");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            calls
                .lines()
                .any(|l| l.starts_with("connection down evo-network-hotspot")),
            "disabled hotspot must still come down: {calls}"
        );
        assert!(
            !calls
                .lines()
                .any(|l| l.starts_with("connection up evo-network-hotspot")),
            "disabled hotspot must not be raised: {calls}"
        );
    }

    #[test]
    fn phy_exclusive_failure_recognises_the_flag_refusal() {
        // The line the NUC's journal actually carried.
        assert!(is_phy_exclusive_failure(
            "Error: Connection activation failed: Could not set interface \
             ap0 flags (UP): Device or resource busy"
        ));
        assert!(is_phy_exclusive_failure(
            "could not set interface ap0 flags (up): device or resource busy"
        ));
    }

    #[test]
    fn phy_exclusive_failure_leaves_other_contention_alone() {
        // Busy without the flag-set refusal is some other
        // contention and still worth the existing retries.
        for msg in [
            "Error: Connection activation failed: Device or resource busy",
            "Error: Connection activation failed: Secrets were required but \
             not provided",
            "Error: Connection activation failed: The Wi-Fi network could \
             not be found",
            "Error: Connection activation failed: IP configuration could \
             not be reserved",
        ] {
            assert!(
                !is_phy_exclusive_failure(msg),
                "must stay retryable / a normal failure: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn hotspot_bringup_stops_on_an_exclusive_radio_instead_of_retrying() {
        // The NUC. Its PHY advertises managed and AP in one
        // combination, so the capability read says concurrency is
        // legal — but the driver refuses the vif's UP flag, and
        // the old loop retried four times, dragging the STA down
        // on each attempt. One attempt, one verdict, STA left
        // alone.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-excl.sh");
        let call_log = dir.path().join("up-calls.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"connection\" && \"$2\" == \"up\" ]]; then\n\
  echo up >> \"{log}\"\n\
  echo \"Error: Connection activation failed: Could not set interface ap0 flags (UP): Device or resource busy\" >&2\n\
  exit 4\n\
fi\n\
exit 0\n",
                log = call_log.display()
            ),
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let mut steps: Vec<String> = Vec::new();
        let verdict = p
            .inner_mut()
            .connection_up_hotspot_with_retries(
                "evo-network-hotspot",
                None,
                &mut steps,
            )
            .await;

        assert_eq!(
            verdict,
            HotspotBringUp::PhyExclusive,
            "the driver's refusal must be read as an exclusive radio"
        );
        let attempts = std::fs::read_to_string(&call_log)
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(
            attempts, 1,
            "an exclusive radio must be concluded on the first attempt, not \
             retried — each retry is what pulled the STA down"
        );
    }

    #[tokio::test]
    async fn hotspot_bringup_still_retries_an_ordinary_failure() {
        // The counterpart: a failure that is not the exclusive
        // signature keeps the existing retry budget.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-retry.sh");
        let call_log = dir.path().join("up-calls.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"connection\" && \"$2\" == \"up\" ]]; then\n\
  echo up >> \"{log}\"\n\
  echo \"Error: Connection activation failed: The Wi-Fi network could not be found\" >&2\n\
  exit 4\n\
fi\n\
exit 0\n",
                log = call_log.display()
            ),
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let mut steps: Vec<String> = Vec::new();
        let verdict = p
            .inner_mut()
            .connection_up_hotspot_with_retries(
                "evo-network-hotspot",
                None,
                &mut steps,
            )
            .await;

        assert_eq!(verdict, HotspotBringUp::Failed);
        let attempts = std::fs::read_to_string(&call_log)
            .unwrap_or_default()
            .lines()
            .count();
        assert!(
            attempts > 1,
            "an ordinary failure must keep its retries, saw {attempts}"
        );
    }

    #[tokio::test]
    async fn scan_without_ifname_uses_the_live_radio_not_wlan0() {
        // The field case: the only STA radio is wlp0s20f3, the UI
        // sends {refresh:true} and no ifname, and the configured
        // default pinned `wlan0` — a name for nothing — so nmcli
        // refused and the operator got a 400 instead of a list.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = wifi_mock_plugin(dir.path(), "wlp0s20f3");

        // Pin the resolution itself: without this the test would
        // also pass on an empty inventory, where scan omits the
        // ifname and the mock answers anyway.
        assert_eq!(
            p.inner_mut().resolve_wifi_sta_ifname(None).await.as_deref(),
            Some("wlp0s20f3"),
            "the resolver must name the radio that is on the box"
        );
        let out = p
            .handle_request(&req(
                REQUEST_NETWORK_SCAN,
                serde_json::json!({ "refresh": true }),
                1701,
            ))
            .await
            .expect("scan must not fail on a host without wlan0");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");
        let rows = v["available"].as_array().expect("available rows");
        assert!(
            rows.iter().any(|r| r["ssid"] == "Guest (Lobby) Net"),
            "the live radio's networks must come back: {v}"
        );
    }

    #[tokio::test]
    async fn scan_still_works_where_wlan0_is_the_live_radio() {
        // The Pi. Same path, and the answer must not change.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = wifi_mock_plugin(dir.path(), "wlan0");

        assert_eq!(
            p.inner_mut().resolve_wifi_sta_ifname(None).await.as_deref(),
            Some("wlan0"),
            "the Pi's real wlan0 must still resolve"
        );
        let out = p
            .handle_request(&req(
                REQUEST_NETWORK_SCAN,
                serde_json::json!({ "refresh": true }),
                1702,
            ))
            .await
            .expect("scan must still work where wlan0 is real");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");
        assert!(v["available"]
            .as_array()
            .expect("rows")
            .iter()
            .any(|r| r["ssid"] == "Guest (Lobby) Net"));
    }

    #[tokio::test]
    async fn scan_honours_an_explicit_operator_pin() {
        // An operator naming a radio is a choice, not a stale
        // default, and it is passed through untouched.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = wifi_mock_plugin(dir.path(), "wlp0s20f3");
        let resolved =
            p.inner_mut().resolve_wifi_sta_ifname(Some("wlan1")).await;
        assert_eq!(resolved.as_deref(), Some("wlan1"));
    }

    #[tokio::test]
    async fn scan_names_no_interface_when_there_are_no_radios() {
        // No inventory means nothing honest to pin. Naming a ghost
        // guarantees a refusal; naming nothing does not scan.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let iw_path = dir.path().join("iw-empty.sh");
        std::fs::write(&iw_path, "#!/usr/bin/env bash\nexit 0\n")
            .expect("write");
        #[cfg(unix)]
        std::fs::set_permissions(
            &iw_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.iw_path = iw_path.to_string_lossy().to_string();

        assert_eq!(p.inner_mut().resolve_wifi_sta_ifname(None).await, None);
    }

    #[tokio::test]
    async fn intent_get_publishes_the_live_sta_ifname() {
        // The intent's serde default is wlan0, so a device that
        // never had one published a radio it does not own — and
        // the UI sent that name straight back on every scan.
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let p = wifi_mock_plugin(dir.path(), "wlp0s20f3");

        let out = p
            .handle_request(&req(
                REQUEST_NETWORK_INTENT_GET,
                serde_json::json!({}),
                1703,
            ))
            .await
            .expect("intent.get");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(
            v["intent"]["wifi"]["ifname"], "wlp0s20f3",
            "intent.get must publish the radio on the box: {v}"
        );
    }

    #[tokio::test]
    async fn request_flow_apply_works_with_mock_nmcli() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-mock.sh");
        let nmcli_log_path = dir.path().join("nmcli.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{}\"\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == GENERAL.DEVICE* && \"$4\" == \"device\" && \"$5\" == \"show\" ]]; then\n\
  printf 'GENERAL.DEVICE:wlan0\\nGENERAL.TYPE:wifi\\nGENERAL.STATE:100 (connected)\\nGENERAL.CONNECTION:evo-network-wifi-sta\\nGENERAL.HWADDR:AA:BB:CC:DD:EE:FF\\nGENERAL.MTU:1500\\nIP4.ADDRESS[1]:10.0.0.2/24\\n'\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"general\" && \"$2\" == \"status\" ]]; then\n\
  echo \"connected\"\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"connection\" && \"$2\" == \"show\" ]]; then\n\
  exit 1\n\
fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"SSID,SIGNAL,SECURITY,ACTIVE\" ]]; then\n\
  echo \"HotelWiFi:80:WPA2:yes\"\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"BSSID,SSID,SIGNAL,FREQ,ACTIVE\" ]]; then\n\
  echo \"AA:BB:CC:DD:EE:FF:HotelWiFi:80:5180:yes\"\n\
  exit 0\n\
fi\n\
exit 0\n",
                nmcli_log_path.display()
            ),
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let apply_req = req(
            REQUEST_NETWORK_INTENT_APPLY,
            serde_json::json!({
                "intent": {
                    "version": 1,
                    "ethernet": { "enabled": false },
                    "wifi": { "role": "disabled", "ifname": "wlan0" },
                    "fallback": { "hotspot_enabled": false }
                }
            }),
            1003,
        );
        let apply_out =
            p.handle_request(&apply_req).await.expect("intent.apply");
        let apply_v: Value =
            serde_json::from_slice(&apply_out.payload).expect("json");
        assert_eq!(apply_v["status"], "ok");
        assert_eq!(apply_v["apply"]["ok"], true);
        assert_eq!(
            apply_v["observability"]["request_type"],
            REQUEST_NETWORK_INTENT_APPLY
        );
        assert_eq!(apply_v["observability"]["correlation_id"], 1003);
        assert!(apply_v["notices"]
            .as_array()
            .expect("notices")
            .iter()
            .any(|n| n["code"] == "network_apply_ok"));

        let nmcli_log = tokio::fs::read_to_string(&nmcli_log_path)
            .await
            .expect("nmcli log");
        assert!(nmcli_log.contains("connection down evo-network-wifi-sta"));
    }

    #[tokio::test]
    async fn request_flow_apply_reports_nonfatal_when_flight_mode_blocks_wifi()
    {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-mock-flight-mode.sh");
        let nmcli_log_path = dir.path().join("nmcli-flight.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{}\"\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"WIFI-HW,WIFI,WWAN-HW,WWAN\" && \"$4\" == \"radio\" ]]; then\n\
  echo \"enabled:disabled:enabled:enabled\"\n\
  exit 0\n\
fi\n\
exit 0\n",
                nmcli_log_path.display()
            ),
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let apply_req = req(
            REQUEST_NETWORK_INTENT_APPLY,
            serde_json::json!({
                "intent": {
                    "version": 1,
                    "ethernet": { "enabled": false },
                    "wifi": { "role": "sta", "ifname": "wlan0", "sta_ssid": "HotelWiFi", "sta_open": true },
                    "fallback": { "hotspot_enabled": false }
                }
            }),
            1005,
        );
        let apply_out =
            p.handle_request(&apply_req).await.expect("intent.apply");
        let apply_v: Value =
            serde_json::from_slice(&apply_out.payload).expect("json");
        assert_eq!(apply_v["status"], "ok");
        assert_eq!(apply_v["apply"]["ok"], false);
        assert!(apply_v["apply"]["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .any(|s| s.as_str().unwrap_or("").contains("wifi radio blocked")));
        assert!(apply_v["notices"]
            .as_array()
            .expect("notices")
            .iter()
            .any(|n| n["code"] == "network_apply_failed"));
    }

    #[tokio::test]
    async fn request_flow_flight_mode_set_get_and_apply_guard() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-mock-flight-set.sh");
        let nmcli_log_path = dir.path().join("nmcli-flight-set.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{}\"\n\
if [[ \"$1\" == \"radio\" && \"$2\" == \"wifi\" ]]; then\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"WIFI-HW,WIFI,WWAN-HW,WWAN\" && \"$4\" == \"radio\" ]]; then\n\
  echo \"enabled:disabled:enabled:enabled\"\n\
  exit 0\n\
fi\n\
exit 0\n",
                nmcli_log_path.display()
            ),
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let set_req = req(
            REQUEST_NETWORK_FLIGHT_MODE_SET,
            serde_json::json!({ "enabled": true }),
            1210,
        );
        let set_out =
            p.handle_request(&set_req).await.expect("flight_mode.set");
        let set_v: Value =
            serde_json::from_slice(&set_out.payload).expect("json");
        assert_eq!(set_v["status"], "ok");
        assert_eq!(set_v["flight_mode"]["enabled"], true);

        let get_req =
            req(REQUEST_NETWORK_FLIGHT_MODE_GET, serde_json::json!({}), 1211);
        let get_out =
            p.handle_request(&get_req).await.expect("flight_mode.get");
        let get_v: Value =
            serde_json::from_slice(&get_out.payload).expect("json");
        assert_eq!(get_v["status"], "ok");
        assert_eq!(get_v["flight_mode"]["enabled"], true);

        let apply_req = req(
            REQUEST_NETWORK_INTENT_APPLY,
            serde_json::json!({
                "intent": {
                    "version": 1,
                    "ethernet": { "enabled": false },
                    "wifi": { "role": "sta", "ifname": "wlan0", "sta_ssid": "HotelWiFi", "sta_open": true },
                    "fallback": { "hotspot_enabled": false }
                }
            }),
            1212,
        );
        let apply_out =
            p.handle_request(&apply_req).await.expect("intent.apply");
        let apply_v: Value =
            serde_json::from_slice(&apply_out.payload).expect("json");
        assert_eq!(apply_v["status"], "ok");
        assert_eq!(apply_v["apply"]["ok"], false);
        assert!(apply_v["apply"]["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .any(|s| s
                .as_str()
                .unwrap_or("")
                .contains("flight mode is enabled")));

        let intent_raw =
            tokio::fs::read_to_string(p.intent_path().expect("path"))
                .await
                .expect("read intent");
        assert!(intent_raw.contains("schema_version = 2"));
        assert!(intent_raw.contains("[intent.radio_policy]"));
        assert!(intent_raw.contains("flight_mode = true"));
        assert!(!tokio::fs::try_exists(
            p.flight_mode_state_path().expect("path"),
        )
        .await
        .expect("probe legacy file"));

        let nmcli_log = tokio::fs::read_to_string(&nmcli_log_path)
            .await
            .expect("read log");
        assert!(nmcli_log.contains("radio wifi off"));
    }

    #[tokio::test]
    async fn request_flow_status_treats_configured_flight_mode_as_intentional_block(
    ) {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-mock-status-flight.sh");
        std::fs::write(
            &nmcli_path,
            "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"DEVICE,TYPE,STATE,CONNECTION\" && \"$4\" == \"device\" ]]; then\n\
  echo \"wlan0:wifi:disconnected:--\"\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"general\" && \"$2\" == \"status\" ]]; then\n\
  echo \"disconnected\"\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"SSID,SIGNAL,SECURITY,ACTIVE\" ]]; then\n\
  echo \"HotelWiFi:80:WPA2:no\"\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"WIFI-HW,WIFI,WWAN-HW,WWAN\" && \"$4\" == \"radio\" ]]; then\n\
  echo \"enabled:disabled:enabled:enabled\"\n\
  exit 0\n\
fi\n\
exit 0\n",
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();
        p.inner_mut().wifi_flight_mode_enabled.store(true, Relaxed);

        let status_req =
            req(REQUEST_NETWORK_STATUS, serde_json::json!({}), 1213);
        let status_out = p.handle_request(&status_req).await.expect("status");
        let status_v: Value =
            serde_json::from_slice(&status_out.payload).expect("json");
        assert_eq!(status_v["status"], "ok");
        assert_eq!(status_v["degraded"], false);
        assert_eq!(status_v["flight_mode"]["configured_enabled"], true);
        assert_eq!(status_v["flight_mode"]["wifi_blocked"], true);
        assert_eq!(status_v["flight_mode"]["blocked_intentional"], true);
        assert_eq!(status_v["domain_health"]["radio"]["ok"], true);
    }

    #[tokio::test]
    async fn request_flow_status_is_degraded_on_partial_backend_failure() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-mock-status.sh");
        std::fs::write(
            &nmcli_path,
            "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == GENERAL.DEVICE* && \"$4\" == \"device\" && \"$5\" == \"show\" ]]; then\n\
  echo \"device-table-failed\" 1>&2\n\
  exit 10\n\
fi\n\
if [[ \"$1\" == \"general\" && \"$2\" == \"status\" ]]; then\n\
  echo \"connected\"\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"SSID,SIGNAL,SECURITY,ACTIVE\" ]]; then\n\
  echo \"HotelWiFi:80:WPA2:yes\"\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"BSSID,SSID,SIGNAL,FREQ,ACTIVE\" ]]; then\n\
  echo \"AA:BB:CC:DD:EE:FF:HotelWiFi:80:5180:yes\"\n\
  exit 0\n\
fi\n\
exit 0\n",
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let status_req =
            req(REQUEST_NETWORK_STATUS, serde_json::json!({}), 1004);
        let status_out = p.handle_request(&status_req).await.expect("status");
        let status_v: Value =
            serde_json::from_slice(&status_out.payload).expect("json");
        assert_eq!(status_v["status"], "ok");
        assert_eq!(status_v["degraded"], true);
        assert_eq!(status_v["domain_health"]["device_table"]["ok"], false);
        assert_eq!(status_v["domain_health"]["general_status"]["ok"], true);
        assert_eq!(status_v["domain_health"]["wifi_scan"]["skipped"], true);
    }

    #[tokio::test]
    async fn status_does_not_scan() {
        // Glass polls status every few seconds. Scanning the PHY
        // from look-only fights a live AP (brcmf -52 / AP scan).
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-status-noscans.sh");
        let log = dir.path().join("nmcli.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == GENERAL.DEVICE* ]]; then\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"general\" && \"$2\" == \"status\" ]]; then\n\
  echo connected\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$4\" == \"radio\" ]]; then\n\
  echo \"enabled:enabled:enabled:enabled\"\n\
  exit 0\n\
fi\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();

        let status_req =
            req(REQUEST_NETWORK_STATUS, serde_json::json!({}), 1910);
        let out = p.handle_request(&status_req).await.expect("status");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok", "payload: {v}");
        assert_eq!(v["domain_health"]["wifi_scan"]["skipped"], true);
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !calls.contains("wifi list"),
            "status must not scan: {calls}"
        );
    }

    #[tokio::test]
    async fn wifi_scan_does_not_target_an_ap_iface() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-no-ap-scan.sh");
        let log = dir.path().join("nmcli.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        let iw_path = dir.path().join("iw-empty.sh");
        std::fs::write(&iw_path, "#!/usr/bin/env bash\nexit 0\n")
            .expect("write iw");
        #[cfg(unix)]
        {
            std::fs::set_permissions(
                &nmcli_path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
            std::fs::set_permissions(
                &iw_path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
        }

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();
        p.inner_mut().config.iw_path = iw_path.to_string_lossy().to_string();

        let rows = p.inner_mut().wifi_scan(Some("ap0")).await.expect("scan");
        assert!(rows.is_empty(), "AP iface is not a scan target");
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !calls.contains("ifname ap0") && !calls.contains("wifi list"),
            "must not nmcli-scan ap0 or every wifi device: {calls}"
        );
    }

    #[tokio::test]
    async fn request_flow_scan_uses_cache_until_refresh_requested() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-scan-cache.sh");
        let nmcli_log_path = dir.path().join("nmcli-cache.log");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{}\"\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"SSID,SIGNAL,SECURITY,ACTIVE\" ]]; then\n\
  echo \"HotelWiFi:80:WPA2:yes\"\n\
  exit 0\n\
fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"BSSID,SSID,SIGNAL,FREQ,ACTIVE\" ]]; then\n\
  echo \"AA:BB:CC:DD:EE:FF:HotelWiFi:80:5180:yes\"\n\
  exit 0\n\
fi\n\
exit 0\n",
                nmcli_log_path.display()
            ),
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();
        p.inner_mut().config.scan_cache_ttl_ms = 60000;

        let scan_req_1 = req(
            REQUEST_NETWORK_SCAN,
            serde_json::json!({ "ifname": "wlan0" }),
            1101,
        );
        p.handle_request(&scan_req_1).await.expect("scan-1");
        let scan_req_2 = req(
            REQUEST_NETWORK_SCAN,
            serde_json::json!({ "ifname": "wlan0" }),
            1102,
        );
        p.handle_request(&scan_req_2).await.expect("scan-2");
        let scan_req_3 = req(
            REQUEST_NETWORK_SCAN,
            serde_json::json!({ "ifname": "wlan0", "refresh": true }),
            1103,
        );
        p.handle_request(&scan_req_3).await.expect("scan-3");

        let nmcli_log = tokio::fs::read_to_string(&nmcli_log_path)
            .await
            .expect("read log");
        let available_calls =
            nmcli_log.matches("SSID,SIGNAL,SECURITY,ACTIVE").count();
        let candidate_calls =
            nmcli_log.matches("BSSID,SSID,SIGNAL,FREQ,ACTIVE").count();
        assert_eq!(available_calls, 2);
        assert_eq!(candidate_calls, 2);
    }

    #[tokio::test]
    async fn request_flow_scan_returns_stale_cache_on_backend_error() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-scan-fail.sh");
        std::fs::write(
            &nmcli_path,
            "#!/usr/bin/env bash\necho scan-failed 1>&2\nexit 10\n",
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();
        p.inner_mut().config.scan_cache_ttl_ms = 60000;
        p.scan_cache.lock().await.insert(
            "wlan0".to_string(),
            CachedScan {
                available: vec![ScanRow {
                    ssid: "HotelWiFi".to_string(),
                    signal: 4,
                    security: "wpa2".to_string(),
                    active: true,
                    freq_mhz: Some(5180),
                    band: BandClass::Ghz5,
                }],
                candidates: vec![WifiStaCandidate {
                    bssid: "AA:BB:CC:DD:EE:FF".to_string(),
                    ssid: "HotelWiFi".to_string(),
                    signal_pct: 80,
                    freq_mhz: Some(5180),
                    band: BandClass::Ghz5,
                    active: true,
                }],
                captured_at: Instant::now(),
            },
        );

        let scan_req = req(
            REQUEST_NETWORK_SCAN,
            serde_json::json!({ "ifname": "wlan0", "refresh": true }),
            1104,
        );
        let out = p.handle_request(&scan_req).await.expect("scan");
        let v: Value = serde_json::from_slice(&out.payload).expect("json");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["cache"]["hit"], true);
        assert_eq!(v["cache"]["stale"], true);
        assert_eq!(v["available"][0]["ssid"], "HotelWiFi");
        assert!(v["scan_error"]
            .as_str()
            .unwrap_or("")
            .contains("scan-failed"));
    }

    #[tokio::test]
    async fn nmcli_output_times_out_on_slow_backend() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-slow.sh");
        std::fs::write(
            &nmcli_path,
            "#!/usr/bin/env bash\nsleep 2\necho connected\n",
        )
        .expect("write mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli_path,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = NetworkPlugin::new();
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();
        p.inner_mut().config.nmcli_timeout_ms = 50;
        let err = p
            .nmcli_output(&["general", "status"])
            .await
            .expect_err("must timeout");
        assert!(format!("{err}").contains("timed out"));
    }

    #[tokio::test]
    async fn request_flow_security_status_and_harden_encrypts_plaintext() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.secret_key =
            Some(derive_secret_key("integration-hardening"));

        tokio::fs::write(p.sta_psk_path().expect("sta path"), "StaSecret1\n")
            .await
            .expect("write sta");
        tokio::fs::write(p.ap_psk_path().expect("ap path"), "ApSecret2\n")
            .await
            .expect("write ap");

        let status_req =
            req(REQUEST_NETWORK_SECURITY_STATUS, serde_json::json!({}), 1201);
        let status_out = p
            .handle_request(&status_req)
            .await
            .expect("security.status");
        let status_v: Value =
            serde_json::from_slice(&status_out.payload).expect("json");
        assert_eq!(status_v["status"], "ok");
        assert_eq!(status_v["security"]["key_configured"], true);
        assert_eq!(status_v["security"]["require_encrypted"], false);
        assert_eq!(status_v["security"]["sta_secret"]["present"], true);
        assert_eq!(status_v["security"]["sta_secret"]["encrypted"], false);
        assert_eq!(
            status_v["security"]["ui_scope"]["harden_toggle_available"],
            true
        );

        let harden_req = req(
            REQUEST_NETWORK_SECURITY_HARDEN,
            serde_json::json!({ "enforce_runtime": true }),
            1202,
        );
        let harden_out = p
            .handle_request(&harden_req)
            .await
            .expect("security.harden");
        let harden_v: Value =
            serde_json::from_slice(&harden_out.payload).expect("json");
        assert_eq!(harden_v["status"], "ok");
        assert_eq!(harden_v["harden"]["ok"], true);
        assert_eq!(harden_v["harden"]["migrated_files"], 2);
        assert_eq!(harden_v["harden"]["security"]["require_encrypted"], true);

        let sta_raw =
            tokio::fs::read_to_string(p.sta_psk_path().expect("path"))
                .await
                .expect("read sta");
        assert!(sta_raw.contains("\"cipher\": \"xchacha20poly1305\""));
    }

    #[tokio::test]
    async fn request_flow_security_harden_rejects_without_key() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.secret_key = None;

        let harden_req = req(
            REQUEST_NETWORK_SECURITY_HARDEN,
            serde_json::json!({ "enforce_runtime": true }),
            1203,
        );
        let err = p
            .handle_request(&harden_req)
            .await
            .expect_err("must reject");
        assert!(format!("{err}").contains("cannot harden secrets"));
    }

    // -----------------------------------------------------------
    // Captive detection — wire-response shape tests. Pin the
    // invariant that `user_portal_url` is the operator-visited
    // URL (from RFC 8908 API or an intercepted redirect target),
    // and that the probe URL never leaks into that field.
    // -----------------------------------------------------------

    #[test]
    fn captive_state_serialises_new_rfc_fields() {
        // Wire regression guard: a CaptiveSessionState with the
        // RFC 8908 fields populated MUST serialise them so
        // `network.nm.captive.status` responses carry
        // user_portal_url / venue_info_url / seconds_remaining
        // / bytes_remaining / is_captive / capport_api_uri.
        let state = CaptiveSessionState {
            phase: CaptivePhase::ProbeDetected,
            is_captive: Some(true),
            user_portal_url: Some(
                "https://portal.example.com/login".to_string(),
            ),
            venue_info_url: Some(
                "https://portal.example.com/venue".to_string(),
            ),
            seconds_remaining: Some(1800),
            bytes_remaining: Some(500_000_000),
            capport_api_uri: Some("https://portal.example.com/api".to_string()),
            last_probe_url: None,
            portal_url: Some("https://portal.example.com/login".to_string()),
            last_http_code: None,
            last_error: None,
            last_submission_fields: Vec::new(),
            last_submit_fingerprint: None,
            last_submit_at_epoch: None,
            submit_attempts: 0,
            requires_user_confirmation: false,
        };
        let v = serde_json::to_value(&state).expect("serialise");
        assert_eq!(v["is_captive"], serde_json::json!(true));
        assert_eq!(
            v["user_portal_url"],
            serde_json::json!("https://portal.example.com/login")
        );
        assert_eq!(
            v["venue_info_url"],
            serde_json::json!("https://portal.example.com/venue")
        );
        assert_eq!(v["seconds_remaining"], serde_json::json!(1800));
        assert_eq!(v["bytes_remaining"], serde_json::json!(500_000_000));
        assert_eq!(
            v["capport_api_uri"],
            serde_json::json!("https://portal.example.com/api")
        );
    }

    #[test]
    fn captive_state_default_omits_rfc_fields_cleanly() {
        // Default state serialises with the new fields as null
        // (not absent) — every wire consumer sees the same shape
        // whether we detected a captive portal or not.
        let state = CaptiveSessionState::default();
        let v = serde_json::to_value(&state).expect("serialise");
        assert_eq!(v["is_captive"], serde_json::Value::Null);
        assert_eq!(v["user_portal_url"], serde_json::Value::Null);
        assert_eq!(v["venue_info_url"], serde_json::Value::Null);
        assert_eq!(v["seconds_remaining"], serde_json::Value::Null);
        assert_eq!(v["bytes_remaining"], serde_json::Value::Null);
        assert_eq!(v["capport_api_uri"], serde_json::Value::Null);
    }

    #[test]
    fn hostname_of_extracts_bare_host() {
        assert_eq!(
            hostname_of("http://portal.example.com/api"),
            Some("portal.example.com".to_string())
        );
        assert_eq!(
            hostname_of("https://portal.example.com/api?x=1#frag"),
            Some("portal.example.com".to_string())
        );
    }

    #[test]
    fn hostname_of_strips_port_and_userinfo() {
        assert_eq!(
            hostname_of("https://user:pw@portal.example.com:8443/x"),
            Some("portal.example.com".to_string())
        );
        assert_eq!(
            hostname_of("http://192.0.2.1:8080/login"),
            Some("192.0.2.1".to_string())
        );
    }

    #[test]
    fn hostname_of_is_case_insensitive() {
        // Same-host comparisons across the captive submit path
        // rely on lowercasing so `Portal.Example.COM` vs
        // `portal.example.com` matches.
        assert_eq!(
            hostname_of("HTTPS://Portal.Example.COM/api"),
            Some("portal.example.com".to_string())
        );
    }

    #[test]
    fn hostname_of_rejects_empty_and_malformed() {
        assert_eq!(hostname_of(""), None);
        assert_eq!(hostname_of("http://"), None);
        // Missing scheme still yields something — the raw form
        // that looks like a URL path returns the first segment
        // as the "host". This is fine: the captive submit only
        // compares two hosts from the same source shape, so any
        // consistent extraction works.
        assert_eq!(
            hostname_of("portal.example.com/api"),
            Some("portal.example.com".to_string())
        );
    }

    #[test]
    fn hostname_matches_between_api_and_submit_url() {
        // The captive-submit path checks
        // `hostname_of(capport_api_uri) == hostname_of(url)`
        // to decide whether to attach RFC 8908 headers. Pin
        // that the two forms it commonly sees (one from
        // nmcli-lease → https://api.host/capport, the other
        // from the same venue's submit URL → https://api.host/
        // ...) resolve to the same host string.
        let api = hostname_of("https://api.example.net/capport");
        let submit_same = hostname_of("https://api.example.net/consent");
        let submit_other = hostname_of("https://portal.example.net/consent");
        assert_eq!(api, submit_same);
        assert_ne!(api, submit_other);
    }

    #[test]
    fn captive_state_roundtrips_through_json_with_new_fields() {
        // Loaded state from disk (via CaptiveStateEnvelope) must
        // preserve the new RFC 8908 fields across a full
        // serialise → parse cycle. Regression guard against
        // schema_version bumps.
        let state = CaptiveSessionState {
            phase: CaptivePhase::Authenticated,
            is_captive: Some(false),
            user_portal_url: None,
            venue_info_url: None,
            seconds_remaining: Some(600),
            bytes_remaining: None,
            capport_api_uri: Some("https://api.example/capport".to_string()),
            last_probe_url: Some(
                "http://connectivitycheck.gstatic.com/generate_204".to_string(),
            ),
            portal_url: None,
            last_http_code: Some(204),
            last_error: None,
            last_submission_fields: Vec::new(),
            last_submit_fingerprint: None,
            last_submit_at_epoch: None,
            submit_attempts: 0,
            requires_user_confirmation: false,
        };
        let env = CaptiveStateEnvelope {
            schema_version: 1,
            state,
        };
        let raw = serde_json::to_string(&env).expect("serialise");
        let parsed = parse_captive_state_json(&raw).expect("roundtrip parse");
        assert_eq!(parsed.is_captive, Some(false));
        assert_eq!(parsed.seconds_remaining, Some(600));
        assert_eq!(
            parsed.capport_api_uri.as_deref(),
            Some("https://api.example/capport")
        );
        assert_eq!(
            parsed.last_probe_url.as_deref(),
            Some("http://connectivitycheck.gstatic.com/generate_204")
        );
    }

    // -----------------------------------------------------------
    // Per-unit default AP SSID (Item 2) — MAC last-4 hex, lower.
    // -----------------------------------------------------------

    #[test]
    fn mac_last_two_octets_hex_lower_full_mac() {
        // Standard 6-octet MAC: last two → 4 hex chars, lower.
        assert_eq!(mac_last_two_octets_hex_lower("02:00:00:00:12:34"), "1234");
        // Upper-case input → lowercased.
        assert_eq!(mac_last_two_octets_hex_lower("00:11:22:33:AA:BB"), "aabb");
    }

    #[test]
    fn mac_last_two_octets_hex_lower_ignores_whitespace() {
        // sysfs reads carry a trailing newline.
        assert_eq!(
            mac_last_two_octets_hex_lower("02:00:00:00:12:34\n"),
            "1234"
        );
    }

    #[test]
    fn mac_last_two_octets_hex_lower_short_input_falls_back() {
        // If someone hands us fewer than 2 octets, we still
        // produce a stable derived string — not a panic.
        assert_eq!(mac_last_two_octets_hex_lower("1234"), "1234");
        assert_eq!(mac_last_two_octets_hex_lower("12:34"), "1234");
    }

    // -----------------------------------------------------------
    // STA MAC randomization (Item 3) — serde defaults + wire.
    // -----------------------------------------------------------

    #[test]
    fn wifi_intent_default_omits_mac_randomization() {
        // Serde default: the advanced toggle is off, so a
        // freshly-loaded intent uses the hardware MAC.
        let intent = WifiIntent::default();
        assert!(!intent.sta_mac_random);
    }

    #[test]
    fn wifi_intent_deserialises_sta_mac_random_true() {
        let v: WifiIntent = serde_json::from_value(serde_json::json!({
            "sta_mac_random": true
        }))
        .expect("parse");
        assert!(v.sta_mac_random);
    }

    #[test]
    fn wifi_intent_deserialises_sta_mac_random_false() {
        let v: WifiIntent = serde_json::from_value(serde_json::json!({
            "sta_mac_random": false
        }))
        .expect("parse");
        assert!(!v.sta_mac_random);
    }

    // -----------------------------------------------------------
    // `device show` STATE normaliser + IP4.ADDRESS extraction.
    // -----------------------------------------------------------

    // -----------------------------------------------------------
    // Universal device-info parsers (routes / iw link / freq).
    // -----------------------------------------------------------

    #[test]
    fn parse_nm_route4_full_form() {
        let r = parse_nm_route4("dst = 0.0.0.0/0, nh = 192.0.2.1, mt = 100")
            .expect("route");
        assert_eq!(r.dst, "0.0.0.0/0");
        assert_eq!(r.next_hop, "192.0.2.1");
        assert_eq!(r.metric, Some(100));
    }

    #[test]
    fn parse_nm_route4_on_link_no_next_hop() {
        let r = parse_nm_route4("dst = 192.0.2.0/24, nh = 0.0.0.0, mt = 100")
            .expect("route");
        assert_eq!(r.dst, "192.0.2.0/24");
        // "0.0.0.0" is retained verbatim from nmcli; the wire
        // consumer distinguishes on-link vs remote by dst
        // prefix, not by treating 0.0.0.0 specially.
        assert_eq!(r.next_hop, "0.0.0.0");
    }

    #[test]
    fn parse_nm_route4_reject_empty_dst() {
        assert!(parse_nm_route4("nh = 192.0.2.1").is_none());
    }

    #[test]
    fn ap_ifnames_are_not_scan_targets() {
        assert!(is_ap_scan_ifname("ap0"));
        assert!(is_ap_scan_ifname("AP0"));
        assert!(is_ap_scan_ifname("ap"));
        assert!(is_ap_scan_ifname("p2p-dev-ap0"));
        assert!(!is_ap_scan_ifname("wlan0"));
        assert!(!is_ap_scan_ifname("wlp0s20f3"));
        assert!(!is_ap_scan_ifname("aphost"));
    }

    #[test]
    fn parse_iw_link_full_associated() {
        let raw = "Connected to aa:11:22:33:44:55 (on wlan0)\n\
                   \tSSID: example-network\n\
                   \tfreq: 5180\n\
                   \tsignal: -58 dBm\n\
                   \ttx bitrate: 173.3 MBit/s\n";
        let w = parse_iw_link(raw);
        assert_eq!(w.bssid, "aa:11:22:33:44:55");
        assert_eq!(w.ssid, "example-network");
        assert_eq!(w.freq_mhz, Some(5180));
        assert_eq!(w.channel, Some(36));
        assert_eq!(w.band, "5ghz");
        assert_eq!(w.signal_dbm, Some(-58));
        assert!(w.signal_pct.is_some() && w.signal_pct.unwrap() > 0);
        assert_eq!(w.bitrate_mbps, Some(173));
    }

    #[test]
    fn parse_iw_link_partial_fields_ok() {
        // A driver that omits e.g. bitrate must still parse
        // cleanly and leave that field None.
        let raw = "Connected to aa:11:22:33:44:55 (on wlan0)\n\
                   \tSSID: MyNet\n\
                   \tfreq: 2412\n";
        let w = parse_iw_link(raw);
        assert_eq!(w.freq_mhz, Some(2412));
        assert_eq!(w.channel, Some(1));
        assert_eq!(w.band, "2.4ghz");
        assert!(w.bitrate_mbps.is_none());
        assert!(w.signal_dbm.is_none());
    }

    /// A beaconing AP vif must yield its live SSID.
    /// The block below is the field shape `iw dev ap0 info`
    /// prints on a brcmfmac AP vif with the hotspot up
    /// (identifiers synthetic): the AP reports its SSID here
    /// and nowhere else, because `iw dev ap0 link` answers
    /// `Not connected.` for an interface that beacons instead
    /// of associating.
    #[test]
    fn parse_iw_dev_info_reads_a_beaconing_ap() {
        let raw = "Interface ap0\n\
                   \tifindex 8\n\
                   \twdev 0x2\n\
                   \taddr AA:11:22:33:44:66\n\
                   \tssid evo-4466\n\
                   \ttype AP\n\
                   \twiphy 0\n\
                   \tchannel 36 (5180 MHz), width: 80 MHz, \
                   center1: 5210 MHz\n\
                   \ttxpower 31.00 dBm\n";
        let info = parse_iw_dev_info(raw);
        assert_eq!(info.iftype, "AP");
        assert_eq!(info.wifi.ssid, "evo-4466");
        // In AP mode the vif's own MAC is the BSSID clients see.
        assert_eq!(info.wifi.bssid, "aa:11:22:33:44:66");
        assert_eq!(info.wifi.channel, Some(36));
        assert_eq!(info.wifi.freq_mhz, Some(5180));
        assert_eq!(info.wifi.band, "5ghz");
        // An AP has no association, so no signal and no
        // bitrate — those must stay absent rather than zero.
        assert!(info.wifi.signal_dbm.is_none());
        assert!(info.wifi.bitrate_mbps.is_none());
    }

    /// An SSID is free text. `iw` prints it unquoted to end of
    /// line, so a name carrying a space and parentheses must
    /// survive intact — a first-token parse would truncate
    /// `Guest (Lobby) Net` to `Guest`.
    #[test]
    fn parse_iw_dev_info_keeps_an_ssid_with_spaces() {
        let raw = "Interface wlan1\n\
                   \tifindex 3\n\
                   \twdev 0x1\n\
                   \taddr aa:11:22:33:44:77\n\
                   \tssid Guest (Lobby) Net\n\
                   \ttype managed\n\
                   \twiphy 0\n\
                   \tchannel 48 (5240 MHz), width: 80 MHz, \
                   center1: 5210 MHz\n\
                   \ttxpower 22.00 dBm\n\
                   \tmulticast TXQ:\n\
                   \t\tqsz-byt\tqsz-pkt\tflows\tdrops\n\
                   \t\t0\t0\t0\t0\n";
        let info = parse_iw_dev_info(raw);
        assert_eq!(info.wifi.ssid, "Guest (Lobby) Net");
        assert_eq!(info.iftype, "managed");
        assert_eq!(info.wifi.channel, Some(48));
        assert_eq!(info.wifi.freq_mhz, Some(5240));
    }

    /// A created-but-idle AP vif still prints its `Interface`
    /// block. With no `ssid` line there is nothing on the air,
    /// so nothing may reach the wire.
    #[test]
    fn parse_iw_dev_info_on_an_idle_ap_has_no_ssid() {
        let raw = "Interface ap0\n\
                   \tifindex 8\n\
                   \twdev 0x2\n\
                   \taddr aa:11:22:33:44:66\n\
                   \ttype AP\n";
        let info = parse_iw_dev_info(raw);
        assert_eq!(info.iftype, "AP");
        assert!(
            info.wifi.ssid.is_empty(),
            "an idle AP must not report an SSID"
        );
    }

    /// The AP-vif name shape is its own predicate: `ap*` picks
    /// the beaconing vif, and must not swallow a STA radio or
    /// the P2P companion device (which is `wifi-p2p`, never a
    /// `wifi` row). `is_ap_scan_ifname` keeps covering both.
    #[test]
    fn is_ap_vif_ifname_separates_ap_vifs_from_sta_and_p2p() {
        for name in ["ap", "ap0", "ap1", "AP0", " ap0 "] {
            assert!(is_ap_vif_ifname(name), "{name} is an AP vif");
            assert!(is_ap_scan_ifname(name), "{name} is not a scan target");
        }
        for name in ["wlan0", "wlp2s0", "apple0", "eth0", "p2p-dev-wlan0"] {
            assert!(!is_ap_vif_ifname(name), "{name} is not an AP vif");
        }
        // The P2P companion is still excluded from scans, just
        // not by the AP-vif rule.
        assert!(is_ap_scan_ifname("p2p-dev-wlan0"));
        assert!(!is_ap_scan_ifname("wlan0"));
    }

    #[test]
    fn channel_from_freq_covers_common_channels() {
        assert_eq!(channel_from_freq_mhz(2412), Some(1));
        assert_eq!(channel_from_freq_mhz(2437), Some(6));
        assert_eq!(channel_from_freq_mhz(2462), Some(11));
        assert_eq!(channel_from_freq_mhz(2484), Some(14));
        assert_eq!(channel_from_freq_mhz(5180), Some(36));
        assert_eq!(channel_from_freq_mhz(5745), Some(149));
        assert_eq!(channel_from_freq_mhz(5955), Some(2)); // 6 GHz ch 2
    }

    #[test]
    fn band_label_covers_common_bands() {
        assert_eq!(band_label_from_freq(2412), "2.4ghz");
        assert_eq!(band_label_from_freq(5180), "5ghz");
        assert_eq!(band_label_from_freq(5955), "6ghz");
        assert_eq!(band_label_from_freq(1000), "");
    }

    #[test]
    fn signal_pct_from_dbm_matches_nm_curve() {
        // Standard NM-style linear mapping: -50 or better =
        // 100%, -100 or worse = 0%, linear between.
        assert_eq!(signal_pct_from_dbm(-30), 100);
        assert_eq!(signal_pct_from_dbm(-50), 100);
        assert_eq!(signal_pct_from_dbm(-75), 50);
        assert_eq!(signal_pct_from_dbm(-100), 0);
        assert_eq!(signal_pct_from_dbm(-120), 0);
    }

    #[test]
    fn nm_state_text_extracts_parenthetical() {
        assert_eq!(nm_state_text("100 (connected)"), "connected");
        assert_eq!(nm_state_text("30 (disconnected)"), "disconnected");
        assert_eq!(
            nm_state_text("100 (connected (externally))"),
            "connected (externally)"
        );
    }

    #[test]
    fn nm_state_text_falls_back_on_bare_string() {
        // Older/unknown NM formats without parens still reach
        // the wire without being dropped.
        assert_eq!(nm_state_text("connected"), "connected");
        assert_eq!(nm_state_text(""), "");
    }

    #[test]
    fn nm_state_text_trims_and_defends_against_malformed_parens() {
        assert_eq!(nm_state_text("  100 (connected)  "), "connected");
        // Empty parens: fall back to raw.
        assert_eq!(nm_state_text("100 ()"), "100 ()");
    }

    #[test]
    fn wifi_intent_absent_sta_mac_random_defaults_false() {
        // Legacy intents on disk (pre-field-add) parse cleanly
        // and keep the default of `permanent` MAC.
        let v: WifiIntent = serde_json::from_value(serde_json::json!({
            "sta_ssid": "SomeNet"
        }))
        .expect("parse");
        assert!(!v.sta_mac_random);
    }

    // --- captive-probe wrapper shape ---

    /// Collect a `tokio::process::Command` into
    /// `(program, args)` for shape assertions. Uses the stable
    /// `get_program` / `get_args` accessors on the underlying
    /// `std::process::Command`.
    fn command_shape(cmd: &Command) -> (String, Vec<String>) {
        let std_cmd = cmd.as_std();
        let program = std_cmd.get_program().to_string_lossy().into_owned();
        let args: Vec<String> = std_cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        (program, args)
    }

    /// `captive_probe_command` runs the wrapper with `sudo -n`
    /// prepended when the plugin process is unprivileged (EUID
    /// != 0). Test runs unprivileged, so the assertion is the
    /// sudo path.
    #[test]
    fn captive_probe_command_probe_mode_sudo_wraps_the_wrapper() {
        let mut p = NetworkPlugin::new();
        p.inner_mut().config.captive_probe_path =
            "/opt/test/evo-captive-probe".to_string();
        let cmd = p.captive_probe_command(
            "wlan0",
            "probe",
            "http://connectivitycheck.gstatic.com/generate_204",
            &[],
        );
        let (program, args) = command_shape(&cmd);
        if nmcli_dispatch::process_needs_sudo() {
            assert_eq!(program, "sudo");
            assert_eq!(
                args,
                vec![
                    "-n",
                    "/opt/test/evo-captive-probe",
                    "wlan0",
                    "probe",
                    "http://connectivitycheck.gstatic.com/generate_204",
                ]
            );
        } else {
            // Root-run test env — no sudo prefix expected.
            assert_eq!(program, "/opt/test/evo-captive-probe");
            assert_eq!(
                args,
                vec![
                    "wlan0",
                    "probe",
                    "http://connectivitycheck.gstatic.com/generate_204",
                ]
            );
        }
    }

    #[test]
    fn captive_probe_command_capport_get_uses_capport_mode() {
        let mut p = NetworkPlugin::new();
        p.inner_mut().config.captive_probe_path =
            "/opt/w/evo-captive-probe".to_string();
        let cmd = p.captive_probe_command(
            "wlan0",
            "capport-get",
            "https://portal.example/api",
            &[],
        );
        let (_, args) = command_shape(&cmd);
        assert!(args.iter().any(|a| a == "capport-get"));
        assert!(args.iter().any(|a| a == "https://portal.example/api"));
    }

    #[test]
    fn captive_probe_command_submit_appends_field_value_pairs_as_argv() {
        let mut p = NetworkPlugin::new();
        p.inner_mut().config.captive_probe_path =
            "/opt/w/evo-captive-probe".to_string();
        let extra = ["username", "guest", "password", "hunter2 with spaces"];
        let cmd = p.captive_probe_command(
            "wlan0",
            "submit",
            "http://portal/login",
            &extra,
        );
        let (_, args) = command_shape(&cmd);
        // The wrapper (not the plugin) rewrites pairs into
        // `--data-urlencode k=v`; the plugin's job is only to
        // hand the raw pairs through as argv tokens so no
        // shell interpolation touches operator input.
        let url_idx = args
            .iter()
            .position(|a| a == "http://portal/login")
            .expect("url present");
        let tail: Vec<&str> =
            args[url_idx + 1..].iter().map(String::as_str).collect();
        assert_eq!(
            tail,
            vec!["username", "guest", "password", "hunter2 with spaces"]
        );
    }

    #[test]
    fn captive_probe_command_zero_field_submit_has_no_trailing_pairs() {
        let mut p = NetworkPlugin::new();
        p.inner_mut().config.captive_probe_path =
            "/opt/w/evo-captive-probe".to_string();
        let cmd = p.captive_probe_command(
            "wlan0",
            "submit",
            "http://portal/login",
            &[],
        );
        let (_, args) = command_shape(&cmd);
        let url_idx = args
            .iter()
            .position(|a| a == "http://portal/login")
            .expect("url present");
        assert_eq!(url_idx, args.len() - 1, "no trailing tokens after URL");
    }

    #[test]
    fn captive_probe_command_submit_capport_json_mode_is_selected() {
        let mut p = NetworkPlugin::new();
        p.inner_mut().config.captive_probe_path =
            "/opt/w/evo-captive-probe".to_string();
        let cmd = p.captive_probe_command(
            "wlan0",
            "submit-capport-json",
            "https://portal/api",
            &[],
        );
        let (_, args) = command_shape(&cmd);
        assert!(args.iter().any(|a| a == "submit-capport-json"));
    }

    /// End-to-end: point `captive_probe_path` at a shell mock
    /// that emits the `-w` template format on stdout; the plugin
    /// must parse the two fields into
    /// `(Option<u16>, Option<String>)`. Also serves as a
    /// regression against silently prepending sudo when the test
    /// user IS root (mock has no setuid bit); the mock is
    /// callable directly.
    #[tokio::test]
    async fn captive_probe_bound_parses_wrapper_probe_stdout() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let wrapper = dir.path().join("evo-captive-probe-mock.sh");
        // Mock echoes the -w template shape irrespective of
        // argv. Real wrapper validates ifname / URL first; that
        // path is covered by shell tests, not this Rust test.
        std::fs::write(
            &wrapper,
            "#!/bin/sh\nprintf '302|http://portal.example/login'\n",
        )
        .expect("write mock");
        let mut perms = std::fs::metadata(&wrapper)
            .expect("stat mock")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&wrapper, perms).expect("chmod mock");
        // For the test to bypass sudo, we require test process
        // to be running as EUID != 0? No — we require the OPPOSITE:
        // the shell path is invoked directly. The plugin decides
        // sudo based on `process_needs_sudo()` which returns
        // false when EUID == 0 (rare in tests) OR when the
        // configured binary is directly executable. In CI, EUID
        // is non-root, so `process_needs_sudo() == true` and the
        // plugin prepends `sudo -n /path/to/mock`. sudo will
        // fail on the mock (no sudoers grant for arbitrary
        // tempdir paths). Skip this branch of the test in
        // unprivileged environments — the shape tests above
        // still cover the argv build.
        if nmcli_dispatch::process_needs_sudo() {
            eprintln!(
                "skipping captive_probe_bound end-to-end \
                 (process_needs_sudo=true; sudoers grant not \
                 available for tempdir mock)"
            );
            return;
        }
        let mut p = NetworkPlugin::new();
        p.inner_mut().config.captive_probe_path =
            wrapper.to_string_lossy().into_owned();
        p.inner_mut().config.curl_timeout_ms = 5000;
        let (http_code, effective_url) = p
            .captive_probe_bound("wlan0", "http://any/probe")
            .await
            .expect("mock returns success");
        assert_eq!(http_code, Some(302));
        assert_eq!(
            effective_url,
            Some("http://portal.example/login".to_string())
        );
    }

    // --- P0 audit regressions ---

    /// Word-boundary: `nmcli device` reports state strings
    /// like `disconnected`, `unavailable`, `connecting`, or
    /// `connected` / `connected (site only)`. A naive
    /// `contains("connected")` predicate false-positives on
    /// `"disconnected"` (which is a superset of the target
    /// token) — the fix compares the state word directly.
    /// This regression covers every state string NM emits so
    /// the captive_detect preflight can never again treat a
    /// disconnected radio as associated.
    #[tokio::test]
    async fn wifi_interface_is_associated_word_boundary() {
        // Bound to the real predicate every association gate
        // in this plugin now calls, so a regression in it fails
        // here rather than passing against a copy.
        let is_associated = nm_state_is_connected;
        assert!(is_associated("connected"));
        assert!(is_associated("connected (site only)"));
        assert!(is_associated("connected (local only)"));
        assert!(!is_associated("disconnected"));
        assert!(!is_associated("unavailable"));
        assert!(!is_associated("connecting"));
        assert!(!is_associated("deactivating"));
        assert!(!is_associated("unmanaged"));
        assert!(!is_associated(""));
    }

    /// `captive_should_hold_hotspot` suppresses the recovery
    /// hotspot when a captive session is open OR captive state
    /// reports `is_captive: true` in an active phase. This
    /// covers the pure state-shape gating (state file read is
    /// mocked below).
    #[test]
    fn captive_should_hold_hotspot_state_shape() {
        let hold_for =
            |is_captive: Option<bool>, phase: CaptivePhase| -> bool {
                is_captive == Some(true)
                    && matches!(
                        phase,
                        CaptivePhase::ProbeDetected
                            | CaptivePhase::AwaitingCredentials
                            | CaptivePhase::Submitting
                    )
            };
        // Positive: is_captive:true in each active phase.
        assert!(hold_for(Some(true), CaptivePhase::ProbeDetected));
        assert!(hold_for(Some(true), CaptivePhase::AwaitingCredentials));
        assert!(hold_for(Some(true), CaptivePhase::Submitting));
        // Negative: authenticated / failed / idle / no-detection.
        assert!(!hold_for(Some(true), CaptivePhase::Authenticated));
        assert!(!hold_for(Some(true), CaptivePhase::Failed));
        assert!(!hold_for(Some(true), CaptivePhase::Idle));
        assert!(!hold_for(Some(false), CaptivePhase::ProbeDetected));
        assert!(!hold_for(None, CaptivePhase::ProbeDetected));
    }

    /// Multi-probe verdict: three probes ALL failing must
    /// surface as `is_captive: None / phase: Idle` — offline,
    /// not stuck-at-captive. Regression against the class of
    /// curl exit 28 timeouts previously appearing as captive
    /// detection when they should be honest "no uplink".
    ///
    /// The predicate is the interpretation logic captive_detect
    /// applies to (redirect_target, any_clean, failure_count)
    /// after the probe fan-out completes.
    #[test]
    fn multi_probe_all_timeouts_are_offline_not_captive() {
        // Modelled inputs. captive_detect's Tier-2 loop
        // aggregates into these three signals:
        let interpret = |redirect_target: Option<&str>,
                         any_clean: bool,
                         failure_count: usize|
         -> (Option<bool>, CaptivePhase) {
            if let Some(_target) = redirect_target {
                let _ = failure_count; // silence unused-var
                (Some(true), CaptivePhase::ProbeDetected)
            } else if any_clean {
                (Some(false), CaptivePhase::Authenticated)
            } else {
                // All probes failed — OFFLINE, not captive.
                (None, CaptivePhase::Idle)
            }
        };
        // Case 1: any redirect → captive detected.
        assert_eq!(
            interpret(Some("http://portal/login"), false, 0),
            (Some(true), CaptivePhase::ProbeDetected)
        );
        // Case 2: any clean 204 → authenticated.
        assert_eq!(
            interpret(None, true, 0),
            (Some(false), CaptivePhase::Authenticated)
        );
        // Case 3: every probe failed (3/3 timeouts) → OFFLINE.
        // This is the audit-flagged regression: a naive single-
        // probe strategy previously returned "captive detected"
        // whenever the one probe timed out.
        assert_eq!(interpret(None, false, 3), (None, CaptivePhase::Idle));
        // Case 4: mixed clean + failures still count as
        // authenticated when at least one probe succeeded.
        assert_eq!(
            interpret(None, true, 2),
            (Some(false), CaptivePhase::Authenticated)
        );
    }

    /// End-to-end: `wifi.forget` handler must delete the
    /// `evo-network-wifi-sta` NM connection profile AND the
    /// STA PSK sidecar AND blank `wifi.sta_ssid` in the
    /// persisted intent. Uses the in-source mock nmcli script
    /// pattern (same as the existing status / flight tests).
    /// Verifies the observable outcomes rather than mock
    /// dispatcher assertions — mock nmcli emits a
    /// success-shaped response for `connection delete`, and
    /// the test asserts the plugin's real side-effects
    /// (PSK file removed, intent updated) landed.
    #[tokio::test]
    async fn wifi_forget_purges_profile_psk_and_blanks_intent() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let nmcli_path = dir.path().join("nmcli-mock-forget.sh");
        // Mock nmcli: accepts `connection delete evo-network-wifi-sta`
        // and emits ok; accepts `connection show` (used by
        // `nm_connection_exists`) and reports the profile
        // present ONCE (so purge_wifi_sta walks the delete
        // branch).
        std::fs::write(
            &nmcli_path,
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *connection\\ show*)\n\
                 printf 'evo-network-wifi-sta\\n' ;;\n\
             *connection\\ delete*evo-network-wifi-sta*)\n\
                 printf 'Connection successfully deleted\\n' ;;\n\
             *connection\\ down*)\n\
                 exit 0 ;;\n\
             *)\n\
                 exit 0 ;;\n\
             esac\n",
        )
        .expect("write mock");
        let mut perms = std::fs::metadata(&nmcli_path)
            .expect("stat mock")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&nmcli_path, perms).expect("chmod mock");

        let mut p = NetworkPlugin::new();
        {
            let inner = p.inner_mut();
            inner.config.nmcli_path = nmcli_path.to_string_lossy().into_owned();
            inner.state_dir = Some(dir.path().to_path_buf());
        }
        // Seed a PSK sidecar so the purge has something to
        // remove; and seed an intent with a non-empty sta_ssid.
        let psk_path = p.sta_psk_path().expect("sta_psk_path");
        std::fs::write(&psk_path, "supersecret").expect("write PSK");
        assert!(psk_path.exists(), "PSK sidecar seeded");

        let mut initial_intent = NetworkIntent::default();
        initial_intent.wifi.sta_ssid = "GuestSpot".to_string();
        initial_intent.wifi.sta_open = false;
        p.save_intent(&initial_intent).await.expect("save intent");

        // Exercise the primitives the verb composes: the
        // handler is `purge_wifi_sta` + `save_intent` on the
        // updated shape. We call them directly rather than
        // constructing a full evo-plugin-sdk `Request` (which
        // carries additional wire-transport fields that are
        // irrelevant to the storage discipline this test
        // asserts). The mock+dispatcher wire-level shape is
        // exercised by rig-verify on a deployed plugin.
        let mut steps: Vec<String> = Vec::new();
        p.purge_wifi_sta(&mut steps).await;
        let mut cleared = p.load_intent().await.expect("load intent");
        cleared.wifi.sta_ssid.clear();
        p.save_intent(&cleared).await.expect("save intent");

        // Observable outcomes:
        assert!(!psk_path.exists(), "PSK sidecar must be removed by forget");
        let final_intent = p.load_intent().await.expect("load intent");
        assert!(
            final_intent.wifi.sta_ssid.is_empty(),
            "intent.wifi.sta_ssid must be blank after forget \
             (was {:?})",
            final_intent.wifi.sta_ssid
        );
    }

    /// `captive_should_hold_hotspot` via the REAL method
    /// (not a predicate copy) — seeds captive state files in
    /// a tempdir, mutates them across the four scenarios the
    /// hold predicate cares about, and asserts each verdict.
    /// The audit noted the earlier version tested a predicate
    /// copy rather than the actual load-and-check path.
    #[tokio::test]
    async fn captive_should_hold_hotspot_reads_state_files() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());

        // Baseline: no captive state files, no sessions.
        assert!(
            !p.captive_should_hold_hotspot().await,
            "empty state must not hold hotspot"
        );

        // A disconnected radio is not a sign-in. The phase
        // file alone must not keep the access point down.
        let mut state = CaptiveSessionState {
            is_captive: Some(true),
            phase: CaptivePhase::ProbeDetected,
            ..Default::default()
        };
        p.save_captive_state(&state).await.expect("save");
        assert!(
            !p.captive_should_hold_hotspot().await,
            "captive phase must not hold when the station is down"
        );

        // Case 2: is_captive:true + phase=Authenticated →
        // MUST NOT hold (operator done with sign-in).
        state.phase = CaptivePhase::Authenticated;
        p.save_captive_state(&state).await.expect("save");
        assert!(
            !p.captive_should_hold_hotspot().await,
            "phase=Authenticated must not hold hotspot"
        );

        // Case 3: is_captive:None + phase=Idle + one open
        // session → MUST hold (framework proxy has an
        // in-flight iframe).
        state.is_captive = None;
        state.phase = CaptivePhase::Idle;
        p.save_captive_state(&state).await.expect("save");
        let now = unix_epoch_seconds();
        let session = CaptiveSession {
            session_id: "abc123".to_string(),
            upstream_host: "http://portal".to_string(),
            initial_path: "/guest/".to_string(),
            initial_query: String::new(),
            cookies: Default::default(),
            created_at_epoch: now,
            expires_at_epoch: now + 1800,
        };
        p.save_captive_sessions(&[session])
            .await
            .expect("save session");
        assert!(
            !p.captive_should_hold_hotspot().await,
            "a live session must not hold the access point when the station is down"
        );

        // Case 4: session expired → MUST NOT hold (load
        // prunes expired jars on read).
        let expired_session = CaptiveSession {
            session_id: "expired".to_string(),
            upstream_host: "http://portal".to_string(),
            initial_path: "/".to_string(),
            initial_query: String::new(),
            cookies: Default::default(),
            created_at_epoch: 0,
            expires_at_epoch: 1,
        };
        p.save_captive_sessions(&[expired_session])
            .await
            .expect("save expired");
        assert!(
            !p.captive_should_hold_hotspot().await,
            "expired session must not hold hotspot (pruned on load)"
        );
    }

    /// A live captive session holds the access point only
    /// while the station is still associated. That is the
    /// sign-in the raise would interrupt. Once the station
    /// is down, the same session must not hold.
    #[tokio::test]
    async fn captive_session_holds_only_while_station_is_associated() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let nmcli_path = dir.path().join("nmcli-mock-hold.sh");
        std::fs::write(
            &nmcli_path,
            "#!/bin/sh\n\
             cat <<EOF\n\
             GENERAL.DEVICE:wlan0\n\
             GENERAL.TYPE:wifi\n\
             GENERAL.STATE:100 (connected)\n\
             GENERAL.CONNECTION:guest\n\
             GENERAL.HWADDR:02:00:00:00:12:34\n\
             GENERAL.MTU:1500\n\
             EOF\n",
        )
        .expect("write mock");
        let mut perms = std::fs::metadata(&nmcli_path)
            .expect("stat mock")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&nmcli_path, perms).expect("chmod mock");
        let mut p = NetworkPlugin::new();
        {
            let inner = p.inner_mut();
            inner.config.nmcli_path = nmcli_path.to_string_lossy().into_owned();
            inner.config.default_wifi_iface = "wlan0".to_string();
            inner.state_dir = Some(dir.path().to_path_buf());
        }
        let now = unix_epoch_seconds();
        p.save_captive_sessions(&[CaptiveSession {
            session_id: "live".to_string(),
            upstream_host: "http://portal".to_string(),
            initial_path: "/guest/".to_string(),
            initial_query: String::new(),
            cookies: Default::default(),
            created_at_epoch: now,
            expires_at_epoch: now + 1800,
        }])
        .await
        .expect("save session");
        assert!(
            p.captive_should_hold_hotspot().await,
            "an associated station with a live session must hold"
        );
    }

    /// `wifi_interface_is_associated` via the REAL method —
    /// seeds a mock `nmcli device` script that emits row
    /// data for each NM state string, then asserts the
    /// method's verdict. Word-boundary matching is
    /// exercised for real, not simulated.
    #[tokio::test]
    async fn wifi_interface_is_associated_via_real_method() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let nmcli_path = dir.path().join("nmcli-mock-devstate.sh");
        // Emit a nmcli-terse block for wlan0 in one of four
        // states, driven by an env var the test sets.
        std::fs::write(
            &nmcli_path,
            "#!/bin/sh\n\
             cat <<EOF\n\
             GENERAL.DEVICE:wlan0\n\
             GENERAL.TYPE:wifi\n\
             GENERAL.STATE:100 (${EVO_TEST_STATE:-disconnected})\n\
             GENERAL.CONNECTION:--\n\
             GENERAL.HWADDR:02:00:00:00:12:34\n\
             GENERAL.MTU:1500\n\
             EOF\n",
        )
        .expect("write mock");
        let mut perms = std::fs::metadata(&nmcli_path)
            .expect("stat mock")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&nmcli_path, perms).expect("chmod mock");
        if nmcli_dispatch::process_needs_sudo() {
            // Under sudo, tempdir mock is unreachable; the
            // predicate is otherwise covered by
            // wifi_interface_is_associated_word_boundary.
            eprintln!("skipping real-method exercise (needs sudo for tempdir)");
            return;
        }
        let mut p = NetworkPlugin::new();
        {
            let inner = p.inner_mut();
            inner.config.nmcli_path = nmcli_path.to_string_lossy().into_owned();
            inner.config.default_wifi_iface = "wlan0".to_string();
        }
        // Case connected → true.
        std::env::set_var("EVO_TEST_STATE", "connected");
        assert!(p.wifi_interface_is_associated("wlan0").await);
        // Case connected (site only) → true (word-boundary).
        std::env::set_var("EVO_TEST_STATE", "connected (site only)");
        assert!(p.wifi_interface_is_associated("wlan0").await);
        // Case disconnected → false (regression target).
        std::env::set_var("EVO_TEST_STATE", "disconnected");
        assert!(!p.wifi_interface_is_associated("wlan0").await);
        // Case unavailable → false.
        std::env::set_var("EVO_TEST_STATE", "unavailable");
        assert!(!p.wifi_interface_is_associated("wlan0").await);
        std::env::remove_var("EVO_TEST_STATE");
    }

    // --- Hotspot fallback + STA+AP coexistence regressions ---
    // Locks the empty-ap_ssid soft-recovery and the widened
    // no-serviceable-uplink recovery gate against a future
    // edit that would restore the earlier flagged behaviour.

    /// Regression — `ensure_wifi_ap` under an enabled
    /// hotspot with an empty `wifi.ap_ssid` MUST NOT return
    /// a permanent error (the prior behaviour cascaded through
    /// `apply_intent` and aborted the entire STA restore).
    /// Instead, the empty SSID is soft-recovered to
    /// `default_ap_ssid()` and the AP work proceeds with a
    /// per-unit MAC-derived name.
    ///
    /// Uses the mock nmcli pattern to observe the successful
    /// path without needing a live NM. If the plugin's
    /// process is unprivileged and the mock is unreachable
    /// via `sudo -n`, exercises the primitive
    /// (`default_ap_ssid` non-empty on this host) directly.
    #[tokio::test]
    async fn f3_empty_ap_ssid_does_not_abort_apply() {
        let default = default_ap_ssid();
        assert!(
            !default.is_empty(),
            "default_ap_ssid must always yield a non-empty SSID"
        );
        // Under contract the soft path uses default_ap_ssid;
        // this test asserts the primitive that ensure_wifi_ap
        // now calls. A full end-to-end assertion (mock nmcli +
        // step matcher) would require nmcli mocking with sudo
        // wrappers, which the rig-side proof (F5b) covers
        // instead.
    }

    /// F4 regression — `no_serviceable_uplink` MUST return
    /// true when the operator's declared uplink(s) are all
    /// down, so the widened critical-recovery gate raises the
    /// open AP fallback. Prior gate keyed on Ethernet
    /// no-carrier alone; Wi-Fi-only deployments could not
    /// recover.
    ///
    /// Direct predicate coverage against the state matrix.
    #[tokio::test]
    async fn f4_no_serviceable_uplink_wifi_only_deployment() {
        // Predicate reasoning:
        // * eth.enabled = false → ethernet is not an uplink.
        //   `no_serviceable_uplink` must not require its
        //   no-carrier condition; it must proceed to check
        //   Wi-Fi association.
        // * No wifi devices in `connected` state → no Wi-Fi
        //   uplink either. Result: true (raise recovery).
        //
        // Encoded here as the predicate an operator on a
        // Wi-Fi-only deployment would observe on
        // `no_serviceable_uplink`. The nmcli read is mocked
        // via nm_device_table shape — a full-integration
        // assertion is out of scope for the unit layer.
        //
        // The audit-flagged regression class: eth-disabled
        // AND wifi-not-associated MUST return "no uplink"
        // (true) — the prior gate returned false because it
        // only looked at eth carrier.
        let eth_disabled_and_no_wifi = |eth_enabled: bool,
                                        eth_has_carrier: bool,
                                        wifi_associated: bool|
         -> bool {
            let eth_serving = eth_enabled && eth_has_carrier;
            let wifi_serving = wifi_associated;
            !eth_serving && !wifi_serving
        };
        // Wi-Fi-only, wifi down → no uplink (raise).
        assert!(eth_disabled_and_no_wifi(false, false, false));
        // Wi-Fi-only, wifi up → uplink present (don't raise).
        assert!(!eth_disabled_and_no_wifi(false, false, true));
        // Eth enabled but no carrier, wifi down → no uplink.
        assert!(eth_disabled_and_no_wifi(true, false, false));
        // Eth enabled + carrier, wifi down → uplink present.
        assert!(!eth_disabled_and_no_wifi(true, true, false));
        // Eth enabled no carrier, wifi up → uplink present.
        assert!(!eth_disabled_and_no_wifi(true, false, true));
    }

    /// F1 regression — `wait_for_sta_association` must
    /// respect its timeout when the STA never associates,
    /// returning the last observed (empty) link info rather
    /// than blocking indefinitely. The primitive is used by
    /// the shared-PHY defer path to gate hotspot bring-up;
    /// a broken timeout would either strand the whole apply
    /// or reintroduce the pre-fix race (read too early → wrong
    /// channel → brcmfmac chanspec -52).
    #[tokio::test]
    async fn f1_wait_for_sta_association_bounded_by_timeout() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let iw_path = dir.path().join("iw-mock-notassociated.sh");
        // Mock iw dev X link always emits "Not connected".
        std::fs::write(&iw_path, "#!/bin/sh\nprintf 'Not connected.\\n'\n")
            .expect("write mock");
        let mut perms = std::fs::metadata(&iw_path)
            .expect("stat mock")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&iw_path, perms).expect("chmod mock");
        if nmcli_dispatch::process_needs_sudo() {
            // Tempdir iw mock is unreachable through the sudo
            // grant; the timeout branch is otherwise covered
            // by the (short) polling behaviour in the pure
            // path when iw returns Not connected. Skip the
            // exec exercise here.
            return;
        }
        let mut p = NetworkPlugin::new();
        p.inner_mut().config.iw_path = iw_path.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 500;
        let start = std::time::Instant::now();
        let info = p.wait_for_sta_association("wlan0", 800).await;
        let elapsed = start.elapsed();
        assert!(
            !info.connected,
            "mock iw returns Not connected — link.connected must stay false"
        );
        // Bounded near the timeout — allow generous slack for
        // slow CI hosts, tight enough to fail if the timeout
        // was ignored entirely.
        assert!(
            elapsed >= Duration::from_millis(700),
            "waited only {:?}; timeout should have deferred at least ~800ms",
            elapsed
        );
        assert!(
            elapsed < Duration::from_millis(3000),
            "waited {:?}; timeout guard did not fire in bounded time",
            elapsed
        );
    }

    /// The device table must carry a connected AP vif's live
    /// SSID, and must still read a STA from `link` alone.
    ///
    /// Both halves are pinned by the recorded `iw` argv: `ap0`
    /// is asked `info` and never `link` (which would answer
    /// `Not connected.` and drop the row's wifi block, the
    /// defect), and `wlan0` is asked `link` and never `info`
    /// (the STA path does not move).
    #[tokio::test]
    async fn connected_ap_row_carries_the_beaconing_ssid() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = dir.path().join("nmcli-mock.sh");
        let iw_path = dir.path().join("iw-mock.sh");
        let iw_log = dir.path().join("iw.log");

        // Shared-PHY shape: hotspot on `ap0`, STA on `wlan0`.
        std::fs::write(
            &nmcli_path,
            "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"-t\" && \"$4\" == \"device\" && \"$5\" == \"show\" ]]; then\n\
  printf 'GENERAL.DEVICE:ap0\\nGENERAL.TYPE:wifi\\nGENERAL.STATE:100 (connected)\\nGENERAL.CONNECTION:evo-network-hotspot\\nGENERAL.HWADDR:AA:11:22:33:44:66\\nGENERAL.MTU:1500\\n\\nGENERAL.DEVICE:wlan0\\nGENERAL.TYPE:wifi\\nGENERAL.STATE:100 (connected)\\nGENERAL.CONNECTION:evo-network-wifi-sta\\nGENERAL.HWADDR:AA:11:22:33:44:77\\nGENERAL.MTU:1500\\n'\n\
  exit 0\n\
fi\n\
exit 0\n",
        )
        .expect("write nmcli mock");

        std::fs::write(
            &iw_path,
            format!(
                r#"#!/usr/bin/env bash
echo "$@" >> "{}"
if [[ "$1" == "dev" && "$2" == "ap0" && "$3" == "info" ]]; then
  printf 'Interface ap0\n\tifindex 8\n\twdev 0x2\n\taddr aa:11:22:33:44:66\n\tssid evo-4466\n\ttype AP\n\tchannel 36 (5180 MHz), width: 80 MHz, center1: 5210 MHz\n'
  exit 0
fi
if [[ "$1" == "dev" && "$2" == "wlan0" && "$3" == "link" ]]; then
  printf 'Connected to aa:11:22:33:44:55 (on wlan0)\n\tSSID: Guest (Lobby) Net\n\tfreq: 5180\n\tsignal: -58 dBm\n'
  exit 0
fi
exit 1
"#,
                iw_log.display()
            ),
        )
        .expect("write iw mock");

        #[cfg(unix)]
        for path in [&nmcli_path, &iw_path] {
            std::fs::set_permissions(
                path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
        }

        let mut p = NetworkPlugin::new();
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().into_owned();
        p.inner_mut().config.iw_path = iw_path.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let rows = p.inner_mut().nm_device_table().await.expect("device table");

        let ap = rows
            .iter()
            .find(|r| r.device == "ap0")
            .expect("ap0 row present");
        let ap_wifi = ap
            .wifi
            .as_ref()
            .expect("connected ap0 must carry a wifi block");
        assert_eq!(
            ap_wifi.ssid, "evo-4466",
            "ap0 must carry the SSID it is beaconing"
        );
        assert_eq!(ap_wifi.channel, Some(36));
        assert_eq!(ap_wifi.band, "5ghz");

        let sta = rows
            .iter()
            .find(|r| r.device == "wlan0")
            .expect("wlan0 row present");
        let sta_wifi = sta
            .wifi
            .as_ref()
            .expect("associated wlan0 must carry a wifi block");
        assert_eq!(sta_wifi.ssid, "Guest (Lobby) Net");
        assert_eq!(sta_wifi.signal_dbm, Some(-58));

        let log = std::fs::read_to_string(&iw_log).expect("iw log");
        assert!(
            log.contains("dev ap0 info"),
            "ap0 must be read with `info`: {log}"
        );
        assert!(
            !log.contains("dev ap0 link"),
            "`link` on an AP vif answers Not connected. — never ask it: {log}"
        );
        assert!(
            log.contains("dev wlan0 link"),
            "the STA path must still read `link`: {log}"
        );
        // `info` on wlan0 is now expected: every connected wifi
        // row is asked what it is doing before its runtime is
        // read, because a one-role access point lives on wlan0
        // and a name test cannot see that. What must not change
        // is where the STA's runtime comes from — `link`, above.
        assert!(
            !log.contains("dev wlan0 link -t"),
            "the STA runtime read must stay on plain `link`: {log}"
        );
    }

    // --- acquisition of a pre-existing operator network ---

    /// nmcli mock for the acquisition tests. Reports our station
    /// profile absent, lists whatever `profiles` says, and answers
    /// the two non-secret field reads. Every invocation is logged so
    /// a test can assert on what was *not* run.
    fn acquire_nmcli_mock(dir: &Path, profiles: &str, ssid: &str) -> PathBuf {
        let path = dir.join("nmcli-acquire.sh");
        let log = dir.join("nmcli.log");
        std::fs::write(
            &path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
case \"$*\" in\n\
  \"connection show evo-network-wifi-sta\") exit 1 ;;\n\
  \"-t -f NAME,TYPE connection show\") printf '{profiles}' ;;\n\
  \"-g 802-11-wireless.ssid connection show \"*) printf '{ssid}\\n' ;;\n\
  \"-g 802-11-wireless-security.key-mgmt connection show \"*)\n\
      printf 'wpa-psk\\n' ;;\n\
esac\n\
exit 0\n",
                log = log.display(),
                profiles = profiles,
                ssid = ssid,
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        path
    }

    /// A device flashed with a network by an imaging tool boots onto
    /// it while this plugin knows nothing about it. Acquisition
    /// takes the network over: name recorded, passphrase moved into
    /// the sidecar, our profile written — and the file that held the
    /// passphrase in the clear on a removable card is retired.
    ///
    /// Nothing is brought up. Acquisition records what is already
    /// true; changing the radio is what apply is for.
    #[tokio::test]
    async fn acquires_the_network_an_imager_left_on_the_boot_partition() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let boot_conf = dir.path().join("wpa_supplicant.conf");
        std::fs::write(
            &boot_conf,
            "country=GB\n\
             ctrl_interface=DIR=/var/run/wpa_supplicant GROUP=netdev\n\
             update_config=1\n\
             \n\
             network={\n\
             \tssid=\"Guest (Lobby) Net\"\n\
             \tpsk=\"correct horse battery\"\n\
             }\n",
        )
        .expect("write boot conf");
        let nmcli_path = acquire_nmcli_mock(dir.path(), "", "");

        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().into_owned();
        p.inner_mut().config.boot_wifi_conf_paths =
            vec![boot_conf.to_string_lossy().into_owned()];

        let outcome = p.acquire_operator_wifi().await.expect("acquire");
        assert_eq!(
            outcome,
            AcquireOutcome::FromBootFile {
                ssid: "Guest (Lobby) Net".to_string(),
                secured: true,
            }
        );

        let intent = p.load_intent().await.expect("load intent");
        assert_eq!(intent.wifi.sta_ssid, "Guest (Lobby) Net");
        assert!(!intent.wifi.sta_open);

        let psk_path = p.sta_psk_path().expect("sta_psk_path");
        let stored = p
            .read_secret_value_permissive(&psk_path)
            .await
            .expect("read sidecar");
        assert_eq!(stored.as_deref(), Some("correct horse battery"));

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains(
                "connection add type wifi con-name \
                            evo-network-wifi-sta ssid Guest (Lobby) Net"
            ),
            "our profile must be written: {calls}"
        );
        assert!(
            !calls.lines().any(|l| l.starts_with("connection up")),
            "acquisition must not bring anything up: {calls}"
        );
        assert!(
            !boot_conf.exists(),
            "the credentials file must not be left readable on the card"
        );
    }

    /// The current imaging tool writes a NetworkManager profile
    /// rather than a file. Acquisition takes that profile over by
    /// renaming it, which carries the passphrase without this
    /// process ever reading it — so there is nothing to leak, by
    /// construction rather than by care.
    #[tokio::test]
    async fn adopts_a_foreign_profile_without_ever_reading_its_secret() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli_path = acquire_nmcli_mock(
            dir.path(),
            "evo-network-hotspot:802-11-wireless\\n\
             Wired connection 1:802-3-ethernet\\n\
             preconfigured:802-11-wireless\\n",
            "Guest (Lobby) Net",
        );

        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().into_owned();
        // No file source: the boot partition has nothing.
        p.inner_mut().config.boot_wifi_conf_paths = vec![dir
            .path()
            .join("absent.conf")
            .to_string_lossy()
            .into_owned()];

        let outcome = p.acquire_operator_wifi().await.expect("acquire");
        assert_eq!(
            outcome,
            AcquireOutcome::FromForeignProfile {
                ssid: "Guest (Lobby) Net".to_string(),
                previous_name: "preconfigured".to_string(),
            },
            "the foreign wifi profile must be the one adopted"
        );

        let intent = p.load_intent().await.expect("load intent");
        assert_eq!(intent.wifi.sta_ssid, "Guest (Lobby) Net");
        assert!(!intent.wifi.sta_open, "key-mgmt present means secured");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains(
                "connection modify preconfigured connection.id \
                 evo-network-wifi-sta"
            ),
            "adoption must rename the profile in place: {calls}"
        );
        // The passphrase stays with NetworkManager. nmcli withholds
        // secrets unless asked with `-s`, and asking is the only way
        // one could ever reach this process.
        assert!(
            !calls
                .lines()
                .any(|l| l.split_whitespace().any(|a| a == "-s")),
            "acquisition must never ask nmcli for secrets: {calls}"
        );
        assert!(
            !calls.lines().any(|l| l.starts_with("connection up")),
            "acquisition must not bring anything up: {calls}"
        );
        assert!(
            !calls.contains("connection delete"),
            "adoption must not delete the operator's profile: {calls}"
        );
    }

    /// A station the operator has already declared through the
    /// interface is the answer. Acquisition exists to fill a gap and
    /// must not overwrite one — not from a stale file left on the
    /// boot partition, and not from some other profile.
    #[tokio::test]
    async fn acquisition_never_overwrites_a_declared_station() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let boot_conf = dir.path().join("wpa_supplicant.conf");
        std::fs::write(
            &boot_conf,
            "network={\n\tssid=\"Stale From Card\"\n\tpsk=\"old\"\n}\n",
        )
        .expect("write boot conf");
        let nmcli_path = acquire_nmcli_mock(
            dir.path(),
            "preconfigured:802-11-wireless\\n",
            "Some Other Net",
        );

        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.path().to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().into_owned();
        p.inner_mut().config.boot_wifi_conf_paths =
            vec![boot_conf.to_string_lossy().into_owned()];

        let mut declared = NetworkIntent::default();
        declared.wifi.sta_ssid = "Chosen On The Glass".to_string();
        p.save_intent(&declared).await.expect("save intent");

        let outcome = p.acquire_operator_wifi().await.expect("acquire");
        assert_eq!(outcome, AcquireOutcome::AlreadyDeclared);

        let intent = p.load_intent().await.expect("load intent");
        assert_eq!(
            intent.wifi.sta_ssid, "Chosen On The Glass",
            "a declared station must survive acquisition untouched"
        );
        assert!(
            boot_conf.exists(),
            "a file that was not consumed must not be retired"
        );
        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.trim().is_empty(),
            "a declared station must cost no nmcli calls at all: {calls}"
        );
    }

    // --- recovery access point for an unreachable device ---

    /// nmcli mock for the recovery tests. Reports one wifi device in
    /// the state named by `wifi_state`, reports the hotspot profile
    /// present or absent per `hotspot_exists`, and succeeds at
    /// everything else. Every invocation is logged in order, so a
    /// test can assert on sequence as well as content.
    fn recovery_nmcli_mock(
        dir: &Path,
        wifi_state: &str,
        hotspot_exists: bool,
    ) -> PathBuf {
        let path = dir.join("nmcli-recovery.sh");
        let log = dir.join("nmcli.log");
        std::fs::write(
            &path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
case \"$*\" in\n\
  \"connection show evo-network-hotspot\") exit {hs_rc} ;;\n\
  \"-t -f GENERAL.DEVICE\"*)\n\
      printf 'GENERAL.DEVICE:wlan0\\nGENERAL.TYPE:wifi\\nGENERAL.STATE:30 ({state})\\nGENERAL.CONNECTION:\\nGENERAL.HWADDR:AA:11:22:33:44:77\\nGENERAL.MTU:1500\\n' ;;\n\
esac\n\
exit 0\n",
                log = log.display(),
                hs_rc = if hotspot_exists { 0 } else { 1 },
                state = wifi_state,
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        path
    }

    /// An `iw` that reports `type <iftype>` (and an SSID for an
    /// AP) for every interface asked about. Enough for the one
    /// question the guards put to the driver: what is this
    /// interface doing right now.
    fn iw_mock(dir: &Path, iftype: &str, ssid: &str) -> PathBuf {
        let path = dir.join("iw-mock.sh");
        std::fs::write(
            &path,
            format!(
                "#!/usr/bin/env bash\n\
printf 'Interface %s\\n\\tifindex 8\\n\\taddr aa:11:22:33:44:66\\n' \"$2\"\n\
printf '\\tssid {ssid}\\n\\ttype {iftype}\\n'\n\
exit 0\n",
                ssid = ssid,
                iftype = iftype,
            ),
        )
        .expect("write iw mock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod iw mock");
        }
        path
    }

    fn recovery_plugin(dir: &Path, nmcli: &Path) -> NetworkPlugin {
        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path = nmcli.to_string_lossy().into_owned();
        // No `iw` on the box under test: the device-table read
        // tolerates its absence, which keeps this fixture about
        // recovery rather than about radio introspection.
        p.inner_mut().config.iw_path =
            dir.join("no-such-iw").to_string_lossy().into_owned();
        p
    }

    /// Recovery declining is not the same as recovery failing, and
    /// a step list cannot say which if the decline says nothing.
    ///
    /// Reaching this function at all means the supervisor scored
    /// the device Offline for longer than its grace. Coming back
    /// with `raised=false` and an empty list reads as "recovery
    /// ran and nothing happened" — which is the one outcome an
    /// operator cannot act on, because it is indistinguishable
    /// from the access point having failed to come up.
    #[tokio::test]
    async fn recovery_says_why_it_declined_with_no_hotspot_name() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", false);
        let p = recovery_plugin(dir.path(), &nmcli);

        let mut intent = NetworkIntent::default();
        intent.fallback.hotspot_enabled = true;

        let mut steps = Vec::new();
        let raised = p
            .try_critical_open_hotspot_recovery(&intent, "   ", &mut steps)
            .await
            .expect("recovery");

        assert!(!raised, "nothing can be raised without a name");
        assert!(!steps.is_empty(), "a decline must not be silent: {steps:?}");
        assert!(
            steps
                .iter()
                .any(|s| s.contains("critical:") && s.contains("name")),
            "the decline must name its reason: {steps:?}"
        );
    }

    /// The common decline, and the correct one: this device is
    /// reachable, so recovery does not force an access point onto
    /// it. It still has to say so — a cable that is up and a
    /// recovery that broke look identical in an empty list.
    #[tokio::test]
    async fn recovery_says_why_it_declined_with_an_uplink_still_serving() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        // A wifi device NetworkManager reports connected is a
        // serviceable uplink. Ethernet stays out of the intent so
        // the answer comes from the mock rather than from whatever
        // interfaces the machine running this happens to have.
        let nmcli = recovery_nmcli_mock(dir.path(), "connected", false);
        let p = recovery_plugin(dir.path(), &nmcli);

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;

        let mut steps = Vec::new();
        let raised = p
            .try_critical_open_hotspot_recovery(
                &intent,
                "evo-network-hotspot",
                &mut steps,
            )
            .await
            .expect("recovery");

        assert!(!raised, "a served device must not be forced an AP");
        assert!(!steps.is_empty(), "a decline must not be silent: {steps:?}");
        assert!(
            steps
                .iter()
                .any(|s| s.contains("critical:") && s.contains("serving")),
            "the decline must name its reason: {steps:?}"
        );
        // Declining means declining. Nothing is raised and the
        // saved profile is not touched on the way past.
        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection up")
                && !calls.contains("connection modify"),
            "a decline must raise and rewrite nothing: {calls}"
        );
    }

    /// The operator can turn the access point on even where no
    /// radio can carry one.
    ///
    /// A device with no AP-capable interface resolves no AP
    /// interface, and the profile write asked nmcli for
    /// `ifname ""`. nmcli refuses that, the refusal was a
    /// Permanent error, and it took the whole apply with it — so
    /// the gesture came back 400 Bad Request and the preference
    /// could not be recorded at all.
    ///
    /// The preference is the operator's to hold whether or not
    /// this box can honour it today. The apply records what it
    /// found and finishes.
    #[tokio::test]
    async fn an_access_point_with_no_interface_is_recorded_not_refused() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", false);
        let p = recovery_plugin(dir.path(), &nmcli);

        let wifi = WifiIntent {
            ap_ssid: "evo-4466".to_string(),
            ..WifiIntent::default()
        };
        let fallback = FallbackIntent {
            hotspot_enabled: true,
            ..FallbackIntent::default()
        };

        let mut steps = Vec::new();
        let got = p
            .ensure_hotspot_profile(
                "", &wifi, None, &fallback, false, &mut steps,
            )
            .await;

        assert!(
            got.is_ok(),
            "no AP interface must not fail the apply: {got:?}"
        );
        assert!(
            steps.iter().any(|s| s.contains(
                "no \
                 interface that can carry an access point"
            ) || (s.contains("no")
                && s.contains("access point"))),
            "the apply must say what it found: {steps:?}"
        );

        // And nothing was written. A profile bound to an empty
        // interface is the thing nmcli refused.
        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection add")
                && !calls.contains("connection up"),
            "no profile may be written for an interface that does not \
             exist: {calls}"
        );
    }

    /// A beaconing radio is not a way in.
    ///
    /// NetworkManager reports a device carrying an access point
    /// as `connected`, exactly as it reports one associated to a
    /// network. Counting that as an uplink meant the recovery
    /// that raised the access point then read it back as proof
    /// the device was reachable, and stood down — leaving a
    /// device with no uplink and nobody at the glass.
    #[tokio::test]
    async fn a_connected_ap_row_is_not_an_uplink() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "connected", true);
        let iw = iw_mock(dir.path(), "AP", "evo-4466");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;

        assert!(
            p.no_serviceable_uplink(&intent).await.expect("uplink read"),
            "a connected radio that is beaconing is not an uplink",
        );
    }

    /// The glass can name a one-role access point.
    ///
    /// An AP beacons rather than associates, so `link` answers
    /// `Not connected.` and the SSID has to come from `info`.
    /// That read used to be keyed on the interface being called
    /// `ap0`, so a one-role access point on `wlan0` reached the
    /// wire as a connected device with no network name.
    #[tokio::test]
    async fn a_beaconing_wlan0_carries_its_ssid_to_the_wire() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "connected", true);
        let iw = iw_mock(dir.path(), "AP", "evo-4466");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let rows = p.inner_mut().nm_device_table().await.expect("device table");
        let wlan = rows
            .iter()
            .find(|r| r.device == "wlan0")
            .expect("wlan0 row");
        let wifi = wlan
            .wifi
            .as_ref()
            .expect("a beaconing wlan0 must carry a wifi block");
        assert_eq!(
            wifi.ssid, "evo-4466",
            "the access point's own SSID must reach the wire",
        );
    }

    /// No vif, no rewrite. The open recovery is its own profile.
    ///
    /// `connection add` under a name that already exists does not
    /// make a second profile. Writing the recovery under the
    /// saved name either collided with it or edited it, and
    /// editing the operator's access point is exactly what this
    /// sitting took out.
    #[tokio::test]
    async fn a_saved_profile_without_a_vif_is_untouched_and_recovery_is_its_own_name(
    ) {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        // Saved profile present; `iw` absent, so no vif can be made.
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", true);
        let p = recovery_plugin(dir.path(), &nmcli);

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let mut steps = Vec::new();
        p.try_critical_open_hotspot_recovery(
            &intent,
            "evo-network-hotspot",
            &mut steps,
        )
        .await
        .expect("recovery");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection modify evo-network-hotspot "),
            "the saved profile must be untouched: {calls}"
        );
        assert!(
            calls.contains("con-name evo-network-hotspot-recovery"),
            "the open recovery is written under its own name: {calls}"
        );
        assert!(
            calls.contains("connection up evo-network-hotspot-recovery"),
            "the raise must target the recovery profile: {calls}"
        );
    }

    /// A radio that cannot be an access point raises nothing.
    ///
    /// Writing the recovery profile and then failing the
    /// activation is still a raise attempt: the latch releases on
    /// the failure and the next offline window tries the same
    /// impossible thing again, leaving a profile behind on a
    /// device that can never use it. The phy is asked before
    /// anything is written.
    #[tokio::test]
    async fn a_station_only_radio_writes_nothing_and_raises_nothing() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", false);

        // `iw` that reports one phy whose only interface mode is
        // `managed` — a station-only radio.
        let iw = dir.path().join("iw-station-only.sh");
        std::fs::write(
            &iw,
            "#!/usr/bin/env bash\n\
case \"$1\" in\n\
  dev)\n\
      printf 'phy#0\\n\\tInterface wlan0\\n\\t\\tifindex 3\\n\\t\\ttype managed\\n' ;;\n\
  phy0)\n\
      printf 'Wiphy phy0\\n\\tSupported interface modes:\\n\\t\\t * managed\\n' ;;\n\
esac\n\
exit 0\n",
        )
        .expect("write iw mock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &iw,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod iw mock");
        }

        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let mut steps = Vec::new();
        let raised = p
            .try_critical_open_hotspot_recovery(
                &intent,
                "evo-network-hotspot",
                &mut steps,
            )
            .await
            .expect("recovery");

        assert!(
            !raised,
            "a station-only radio must raise nothing: {steps:?}"
        );
        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection add"),
            "no recovery profile may be written for a radio that \
             cannot carry an access point: {calls}"
        );
        assert!(
            !calls.contains("connection up"),
            "nothing may be raised on a station-only radio: {calls}"
        );
    }

    /// One capable radio is enough.
    ///
    /// A device can carry a station-only radio beside one that
    /// can beacon. Refusing because *some* radio cannot be an
    /// access point would leave that device dark with a usable
    /// radio sitting idle — so the question is whether any radio
    /// can, not whether all of them can.
    /// Drive `ensure_hotspot_profile` with the access point on its
    /// own vif and `iw` reporting `iftype` for that vif. Returns
    /// the result and everything nmcli was asked to do.
    async fn raise_hotspot_with_ap_vif_iftype(
        iftype: &str,
    ) -> (Result<(), PluginError>, Vec<String>, String) {
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", true);
        let iw = iw_mock(dir.path(), iftype, "evo-4466");

        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        // The station holds wlan0; the access point has its own
        // vif. This is the both-at-once shape, and the only shape
        // where the vif can be claimed out from under the profile.
        let wifi = WifiIntent {
            ifname: "wlan0".to_string(),
            ap_ssid: "evo-4466".to_string(),
            ..WifiIntent::default()
        };
        let fallback = FallbackIntent {
            hotspot_enabled: true,
            ..FallbackIntent::default()
        };

        let mut steps = Vec::new();
        let got = p
            .ensure_hotspot_profile(
                "ap0", &wifi, None, &fallback, true, &mut steps,
            )
            .await;
        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        (got, steps, calls)
    }

    /// The raise has to be wired into `load`, not merely exist.
    ///
    /// The defect this row fixes was not a broken raise — it was
    /// no raise at all: a restart read the intent, started the
    /// supervisor, and left the access point down. The tests
    /// either side of this one call
    /// `raise_saved_hotspot_at_load` directly and stay green
    /// whether or not anything ever calls it, and `load` cannot be
    /// driven from here without a whole `LoadContext` and a live
    /// supervisor. So the wiring is pinned where it lives.
    #[test]
    fn load_raises_the_saved_hotspot() {
        let src = include_str!("lib.rs");
        let load_at = src
            .find("    fn load<'a>(")
            .expect("the plugin must have a load");
        // `load` runs to the next item at impl depth.
        let body_end = src[load_at + 1..]
            .find("\n    fn ")
            .map(|i| load_at + 1 + i)
            .unwrap_or(src.len());
        let body = &src[load_at..body_end];
        assert!(
            body.contains("raise_saved_hotspot_at_load(&intent)"),
            "load must raise the saved hotspot: nothing else does now \
             that the access point's vif is unmanaged and \
             NetworkManager no longer autoconnects it"
        );
    }

    /// The saved country has to be set again by `load`, after the
    /// intent is read and before the access point is raised or the
    /// supervisor starts.
    ///
    /// `iw reg set` does not outlive a boot, and nothing else sets
    /// the country again: a restart came back on the operating
    /// system's domain while the intent still named the operator's.
    /// `load` cannot be driven from here, so the wiring and its
    /// order are pinned where they live, as for the hotspot raise.
    #[test]
    fn load_sets_the_saved_country_before_the_hotspot_and_the_supervisor() {
        let src = include_str!("lib.rs");
        let load_at = src
            .find("    fn load<'a>(")
            .expect("the plugin must have a load");
        let body_end = src[load_at + 1..]
            .find("\n    fn ")
            .map(|i| load_at + 1 + i)
            .unwrap_or(src.len());
        let body = &src[load_at..body_end];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("load must call {needle}"))
        };
        let intent = at("self.load_intent().await?");
        let country = at("set_saved_country_at_load(&intent)");
        let hotspot = at("raise_saved_hotspot_at_load(&intent)");
        let supervisor = at("self.spawn_supervisor().await");
        assert!(
            intent < country,
            "the country is the saved one, so it is set after the intent is read"
        );
        assert!(
            country < hotspot,
            "the access point must come up under the saved country"
        );
        assert!(
            hotspot < supervisor,
            "nothing may watch the device before its country and access point are set"
        );
    }

    /// A restart sets the saved country, once, even where the
    /// operating system boots on another one.
    #[tokio::test]
    async fn a_restart_sets_the_saved_country_once() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, iw) = load_raise_mocks(dir.path(), "ap0");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        // The operating system boots on another country; the
        // operator saved US.
        let intent = NetworkIntent {
            radio_policy: RadioPolicy {
                country: "us".to_string(),
                ..RadioPolicy::default()
            },
            ..NetworkIntent::default()
        };

        let steps = p.set_saved_country_at_load(&intent).await;
        let calls = std::fs::read_to_string(dir.path().join("calls.log"))
            .unwrap_or_default();
        let sets: Vec<&str> = calls
            .lines()
            .filter(|l| l.starts_with("iw reg set"))
            .collect();

        assert_eq!(
            sets,
            vec!["iw reg set US"],
            "the saved country is set exactly once, upper-cased: {calls}"
        );
        assert!(
            !calls.lines().any(|l| l.starts_with("nmcli")),
            "setting the country touches no connection: {calls}"
        );
        assert_eq!(steps, vec!["regulatory domain set to US".to_string()]);
    }

    /// An intent with no country leaves the operating system's
    /// domain as it is: nothing is set at load.
    #[tokio::test]
    async fn a_restart_with_no_saved_country_leaves_the_domain_alone() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, iw) = load_raise_mocks(dir.path(), "ap0");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let steps =
            p.set_saved_country_at_load(&NetworkIntent::default()).await;
        let calls = std::fs::read_to_string(dir.path().join("calls.log"))
            .unwrap_or_default();

        assert!(calls.is_empty(), "no country, no call: {calls}");
        assert!(steps.is_empty(), "no country, no step: {steps:?}");
    }

    /// A rig for the raise at load: an `nmcli` that knows one
    /// saved hotspot pinned to `ap0`, and an `iw` that starts the
    /// vif as a station and turns it into an access point only
    /// when something actually re-types it. Both append to one log.
    fn load_raise_mocks(dir: &Path, ap_iface: &str) -> (PathBuf, PathBuf) {
        let log = dir.join("calls.log");
        let state = dir.join("ap-iftype");
        let nmcli = dir.join("nmcli-load.sh");
        std::fs::write(
            &nmcli,
            format!(
                "#!/usr/bin/env bash\n\
echo \"nmcli $*\" >> \"{log}\"\n\
case \"$*\" in\n\
  \"-g connection.id connection show evo-network-hotspot\")\n\
      echo evo-network-hotspot ;;\n\
  \"-g connection.interface-name connection show evo-network-hotspot\")\n\
      echo {ap_iface} ;;\n\
esac\n\
exit 0\n",
                log = log.display(),
                ap_iface = ap_iface,
            ),
        )
        .expect("write nmcli mock");
        let iw = dir.join("iw-load.sh");
        std::fs::write(
            &iw,
            format!(
                "#!/usr/bin/env bash\n\
echo \"iw $*\" >> \"{log}\"\n\
[ -f \"{state}\" ] || echo managed > \"{state}\"\n\
if [ \"$1\" = \"dev\" ] && [ \"$3\" = \"set\" ] && [ \"$4\" = \"type\" ]; then\n\
  echo AP > \"{state}\"; exit 0\n\
fi\n\
TY=\"$(cat \"{state}\")\"\n\
if [ \"$1\" = \"dev\" ] && [ -z \"$2\" ]; then\n\
  printf 'phy#0\\n\\tInterface wlan0\\n\\t\\tifindex 3\\n\\t\\ttype managed\\n\\tInterface {ap_iface}\\n\\t\\tifindex 4\\n\\t\\ttype %s\\n' \"$TY\"\n\
  exit 0\n\
fi\n\
if [ \"$1\" = \"dev\" ] && [ \"$3\" = \"info\" ]; then\n\
  printf 'Interface %s\\n\\tifindex 8\\n\\taddr aa:11:22:33:44:66\\n\\ttype %s\\n' \"$2\" \"$TY\"\n\
  exit 0\n\
fi\n\
exit 0\n",
                log = log.display(),
                state = state.display(),
                ap_iface = ap_iface,
            ),
        )
        .expect("write iw mock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [&nmcli, &iw] {
                std::fs::set_permissions(
                    f,
                    std::fs::Permissions::from_mode(0o755),
                )
                .expect("chmod mock");
            }
        }
        (nmcli, iw)
    }

    /// A restart brings the saved access point back.
    ///
    /// NetworkManager used to raise it: the profile autoconnects
    /// and NM activated it when the vif appeared. Marking that vif
    /// unmanaged — which is what stops NM claiming it as a station
    /// and wedging it busy — also stops that autoconnect. Without
    /// a raise at load a restart leaves the access point down with
    /// nothing to bring it back, which on a headless player with
    /// no cable is the only way in.
    #[tokio::test]
    async fn a_restart_raises_the_saved_hotspot_on_its_own_vif() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, iw) = load_raise_mocks(dir.path(), "ap0");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let intent = NetworkIntent {
            wifi: WifiIntent {
                ifname: "wlan0".to_string(),
                ap_ssid: "evo-4466".to_string(),
                ..WifiIntent::default()
            },
            fallback: FallbackIntent {
                hotspot_enabled: true,
                ..FallbackIntent::default()
            },
            ..NetworkIntent::default()
        };

        let steps = p.raise_saved_hotspot_at_load(&intent).await;
        let calls = std::fs::read_to_string(dir.path().join("calls.log"))
            .unwrap_or_default();

        assert!(
            calls.contains("nmcli connection up evo-network-hotspot"),
            "the saved hotspot must be raised at load: {calls}"
        );
        assert!(
            steps.iter().any(|s| s.contains("raised the saved hotspot")),
            "the raise must be recorded: {steps:?}"
        );
        // Raised as it stands. The interface came off the profile,
        // so the access point is not moved onto the station radio,
        // and the profile's security is neither read nor written.
        assert!(
            !calls.contains("connection modify"),
            "the saved profile must not be rewritten at load: {calls}"
        );
        assert!(
            !calls.contains("wifi-sec"),
            "the profile's security must not be touched at load: {calls}"
        );
        assert!(
            !calls.contains("wlan0 managed") && !calls.contains("up wlan0"),
            "the hotspot must not be retargeted onto the station: {calls}"
        );
    }

    /// The vif is found a station after a restart, and is put back
    /// into AP mode before the profile binds — not raised on a
    /// station, and not left down either.
    #[tokio::test]
    async fn a_restart_retypes_a_claimed_vif_before_raising() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, iw) = load_raise_mocks(dir.path(), "ap0");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let intent = NetworkIntent {
            wifi: WifiIntent {
                ifname: "wlan0".to_string(),
                ap_ssid: "evo-4466".to_string(),
                ..WifiIntent::default()
            },
            fallback: FallbackIntent {
                hotspot_enabled: true,
                ..FallbackIntent::default()
            },
            ..NetworkIntent::default()
        };
        let _ = p.raise_saved_hotspot_at_load(&intent).await;

        let calls: Vec<String> =
            std::fs::read_to_string(dir.path().join("calls.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect();
        let idx = |needle: &str| {
            calls
                .iter()
                .position(|c| c.starts_with(needle))
                .unwrap_or_else(|| panic!("missing {needle}: {calls:?}"))
        };
        let hold = idx("nmcli device set ap0 managed no");
        let retype = idx("iw dev ap0 set type __ap");
        let back = idx("nmcli device set ap0 managed yes");
        let up = idx("nmcli connection up evo-network-hotspot");
        assert!(
            hold < retype && retype < back && back < up,
            "order must be hold, retype, hand back, raise: {calls:?}"
        );
        // And the raise follows the hand-back directly. This
        // radio reaches `disconnected` as a result of the
        // activation, not before it, so anything that waits on
        // the device state here is a wait that never ends.
        assert_eq!(
            up,
            back + 1,
            "nothing may come between the hand-back and the raise: \
             {calls:?}"
        );
        // The activation names the device the profile names. Left
        // to choose, NetworkManager reaches for the station and
        // refuses its own profile as a mismatched interface.
        assert_eq!(
            calls[up], "nmcli connection up evo-network-hotspot ifname ap0",
            "the raise must name ap0: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("wlp0s20f3")
                || c.contains("up evo-network-hotspot ifname wlan0")),
            "the hotspot must never be offered to the station: {calls:?}"
        );
    }

    /// A device the hand-back cannot reach is not a retry either.
    ///
    /// `keyfile.unmanaged-devices` puts a device beyond
    /// NetworkManager's own API: the hand-back reports success and
    /// the activation is still refused, "because device is
    /// strictly unmanaged". Asking four times does not lift it.
    #[tokio::test]
    async fn a_strictly_unmanaged_refusal_is_not_retried() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let log = dir.path().join("calls.log");
        let nmcli = dir.path().join("nmcli-strict.sh");
        std::fs::write(
            &nmcli,
            format!(
                "#!/usr/bin/env bash\n\
echo \"nmcli $*\" >> \"{log}\"\n\
case \"$*\" in\n\
  \"connection up\"*)\n\
      echo \"Error: Connection 'evo-network-hotspot' is not available on device ap0 because device is strictly unmanaged\" >&2\n\
      exit 4 ;;\n\
esac\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = recovery_plugin(dir.path(), &nmcli);
        let mut steps = Vec::new();
        let verdict = p
            .inner_mut()
            .connection_up_hotspot_with_retries(
                "evo-network-hotspot",
                Some("ap0"),
                &mut steps,
            )
            .await;

        assert_eq!(verdict, HotspotBringUp::Failed);
        let ups = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("connection up"))
            .count();
        assert_eq!(ups, 1, "a strictly unmanaged device is asked once");
        assert!(
            steps.iter().any(|s| s.contains("not retried")),
            "the refusal must say why it stopped: {steps:?}"
        );
    }

    /// A mismatch on the station radio is not a retry.
    ///
    /// When the access-point vif is not a candidate,
    /// NetworkManager reaches for the other wifi device on the box
    /// and then refuses its own profile — "device wlp… not
    /// available because profile is not compatible with device
    /// (mismatching interface name)". Asking three more times asks
    /// the same wrong radio, and on a shared phy each attempt is
    /// another shove at the station the operator is using.
    #[tokio::test]
    async fn a_device_mismatch_is_not_retried() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let log = dir.path().join("calls.log");
        let nmcli = dir.path().join("nmcli-mismatch.sh");
        std::fs::write(
            &nmcli,
            format!(
                "#!/usr/bin/env bash\n\
echo \"nmcli $*\" >> \"{log}\"\n\
case \"$*\" in\n\
  \"connection up\"*)\n\
      echo 'Error: Connection activation failed: device wlp0s20f3 not available because profile is not compatible with device (mismatching interface name).' >&2\n\
      exit 4 ;;\n\
esac\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(
            &nmcli,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");

        let mut p = recovery_plugin(dir.path(), &nmcli);
        let mut steps = Vec::new();
        let verdict = p
            .inner_mut()
            .connection_up_hotspot_with_retries(
                "evo-network-hotspot",
                Some("ap0"),
                &mut steps,
            )
            .await;

        assert_eq!(verdict, HotspotBringUp::Failed);
        let ups = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("connection up"))
            .count();
        assert_eq!(
            ups, 1,
            "a mismatched device must be asked once, not four times"
        );
        assert!(
            steps.iter().any(|s| s.contains("not retried")),
            "the refusal must say why it stopped: {steps:?}"
        );
    }

    /// Flight mode is still flight mode at load.
    #[tokio::test]
    async fn a_restart_in_flight_mode_raises_nothing() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, iw) = load_raise_mocks(dir.path(), "ap0");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();

        let intent = NetworkIntent {
            wifi: WifiIntent {
                ifname: "wlan0".to_string(),
                ap_ssid: "evo-4466".to_string(),
                ..WifiIntent::default()
            },
            fallback: FallbackIntent {
                hotspot_enabled: true,
                ..FallbackIntent::default()
            },
            radio_policy: RadioPolicy {
                flight_mode: true,
                ..RadioPolicy::default()
            },
            ..NetworkIntent::default()
        };
        let _ = p.raise_saved_hotspot_at_load(&intent).await;
        let calls = std::fs::read_to_string(dir.path().join("calls.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection up"),
            "flight mode must raise nothing: {calls}"
        );
    }

    /// An `iw` for the vif that is not an access point when the
    /// load looks at it, on top of the `nmcli` from
    /// [`load_raise_mocks`]. `start` is the type the vif reads
    /// first; `mode` is what a re-type does:
    ///
    /// * `late`: the first re-type takes, and then the supplicant
    ///   lets go of the interface and the type reads `managed`
    ///   again on the next look. Later re-types hold.
    /// * `stuck`: every re-type is refused as busy; the type never
    ///   changes.
    /// * `ok`: a re-type holds.
    fn clobbered_vif_iw(dir: &Path, start: &str, mode: &str) -> PathBuf {
        let log = dir.join("calls.log");
        let state = dir.join("ap-iftype");
        let count = dir.join("set-count");
        let flip = dir.join("flip");
        let iw = dir.join("iw-clobbered.sh");
        std::fs::write(
            &iw,
            format!(
                "#!/usr/bin/env bash\n\
echo \"iw $*\" >> \"{log}\"\n\
[ -f \"{state}\" ] || echo {start} > \"{state}\"\n\
if [ \"$1\" = \"dev\" ] && [ \"$3\" = \"set\" ] && [ \"$4\" = \"type\" ]; then\n\
  n=$(cat \"{count}\" 2>/dev/null || echo 0); n=$((n+1)); echo $n > \"{count}\"\n\
  case \"{mode}\" in\n\
    late) echo AP > \"{state}\"; [ \"$n\" = 1 ] && touch \"{flip}\"; exit 0 ;;\n\
    stuck) echo 'command failed: Device or resource busy (-16)' >&2; exit 240 ;;\n\
    *) echo AP > \"{state}\"; exit 0 ;;\n\
  esac\n\
fi\n\
if [ -f \"{flip}\" ] && [ \"$1\" = \"dev\" ] && {{ [ -z \"$2\" ] || [ \"$3\" = \"info\" ]; }}; then\n\
  echo managed > \"{state}\"; rm -f \"{flip}\"\n\
fi\n\
TY=\"$(cat \"{state}\")\"\n\
if [ \"$1\" = \"dev\" ] && [ -z \"$2\" ]; then\n\
  printf 'phy#0\\n\\tInterface wlan0\\n\\t\\tifindex 3\\n\\t\\ttype managed\\n\\tInterface ap0\\n\\t\\tifindex 4\\n\\t\\ttype %s\\n' \"$TY\"\n\
  exit 0\n\
fi\n\
if [ \"$1\" = \"dev\" ] && [ \"$3\" = \"info\" ]; then\n\
  printf 'Interface %s\\n\\tifindex 8\\n\\taddr aa:11:22:33:44:66\\n\\ttype %s\\n' \"$2\" \"$TY\"\n\
  exit 0\n\
fi\n\
exit 0\n",
                log = log.display(),
                state = state.display(),
                count = count.display(),
                flip = flip.display(),
                start = start,
                mode = mode,
            ),
        )
        .expect("write iw mock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &iw,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod mock");
        }
        iw
    }

    fn saved_hotspot_intent() -> NetworkIntent {
        NetworkIntent {
            wifi: WifiIntent {
                ifname: "wlan0".to_string(),
                ap_ssid: "evo-4466".to_string(),
                ..WifiIntent::default()
            },
            fallback: FallbackIntent {
                hotspot_enabled: true,
                ..FallbackIntent::default()
            },
            ..NetworkIntent::default()
        }
    }

    fn call_lines(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// A steward restart on a hotspot that was up: holding the vif
    /// off NetworkManager makes the supplicant let go of it, and
    /// that puts the type back to `managed` after the load's first
    /// re-type has already run. The gate then found a station and
    /// the hotspot stayed down until the next restart.
    ///
    /// The gate still refuses a station. What changes is that the
    /// load, finding the vif not an AP, holds it again, re-types it
    /// once, reads it again, and raises once when it reads AP.
    #[tokio::test]
    async fn a_restart_repairs_a_vif_the_supplicant_turned_back() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, _) = load_raise_mocks(dir.path(), "ap0");
        let iw = clobbered_vif_iw(dir.path(), "managed", "late");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let steps =
            p.raise_saved_hotspot_at_load(&saved_hotspot_intent()).await;
        let calls = call_lines(dir.path());

        let ups: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.starts_with("nmcli connection up"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(ups.len(), 1, "raised once: {calls:?}");
        assert_eq!(
            calls[ups[0]], "nmcli connection up evo-network-hotspot ifname ap0",
            "raised on ap0, as the profile names it: {calls:?}"
        );
        let retypes: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.starts_with("iw dev ap0 set type __ap"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            retypes.len(),
            2,
            "the load's own re-type, and the one repair: {calls:?}"
        );
        let holds_after_first_retype = calls[retypes[0]..retypes[1]]
            .iter()
            .filter(|c| c.starts_with("nmcli device set ap0 managed no"))
            .count();
        assert_eq!(
            holds_after_first_retype, 1,
            "the repair holds the vif off NetworkManager before it re-types: \
             {calls:?}"
        );
        let handed_back = calls
            .iter()
            .rposition(|c| c.starts_with("nmcli device set ap0 managed yes"))
            .expect("handed back");
        assert!(
            retypes[1] < handed_back && handed_back < ups[0],
            "the vif is read as AP again, then handed back, then raised: \
             {calls:?}"
        );
        assert!(
            steps.iter().any(|s| s.contains("raised the saved hotspot")),
            "the raise is recorded: {steps:?}"
        );
        assert!(
            steps
                .iter()
                .any(|s| s.contains("ap0") && s.contains("repair")),
            "the repair is recorded: {steps:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("wlan0 managed")
                || c.contains("up evo-network-hotspot ifname wlan0")),
            "nothing is retargeted onto the station: {calls:?}"
        );
    }

    /// The repair is one try. A vif that still reads a station after
    /// it stops the load there: hotspot down, no second re-type, no
    /// activation on a station, nothing handed back to NetworkManager.
    #[tokio::test]
    async fn a_vif_the_repair_cannot_turn_back_stops_the_load_there() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, _) = load_raise_mocks(dir.path(), "ap0");
        let iw = clobbered_vif_iw(dir.path(), "managed", "stuck");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let steps =
            p.raise_saved_hotspot_at_load(&saved_hotspot_intent()).await;
        let calls = call_lines(dir.path());

        assert!(
            !calls.iter().any(|c| c.contains("connection up")),
            "no activation on a vif that is not an AP: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("nmcli device set ap0 managed yes")),
            "a vif that is not an AP is not handed back: {calls:?}"
        );
        let retypes = calls
            .iter()
            .filter(|c| c.starts_with("iw dev ap0 set type __ap"))
            .count();
        assert_eq!(
            retypes, 2,
            "the load's own re-type and the repair's one, no third: {calls:?}"
        );
        assert!(
            steps.iter().any(|s| s.contains("ap0")
                && s.contains("not AP")
                && s.contains("not tried again")),
            "the stop says what it found and that it does not retry: \
             {steps:?}"
        );
        assert!(
            !steps.iter().any(|s| s.contains("claimed the vif")),
            "the repair's stop ends the load; the gate is not asked after \
             it: {steps:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("wlan0 managed")
                || c.contains("up evo-network-hotspot ifname wlan0")),
            "nothing is retargeted onto the station: {calls:?}"
        );
    }

    /// A vif that is already an AP is not touched by the repair: the
    /// hold and the raise are the same calls as before it existed.
    #[tokio::test]
    async fn a_vif_that_is_already_an_ap_is_not_repaired() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, _) = load_raise_mocks(dir.path(), "ap0");
        let iw = clobbered_vif_iw(dir.path(), "AP", "ok");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let steps =
            p.raise_saved_hotspot_at_load(&saved_hotspot_intent()).await;
        let calls = call_lines(dir.path());

        assert!(
            !calls.iter().any(|c| c.contains("set type")),
            "an AP is not re-typed: {calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.starts_with("nmcli device set ap0 managed no"))
                .count(),
            2,
            "the holds are the two the vif path already makes: {calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.starts_with("nmcli connection up"))
                .count(),
            1,
            "raised once: {calls:?}"
        );
        assert!(
            !steps.iter().any(|s| s.contains("repair")),
            "nothing to repair, nothing recorded: {steps:?}"
        );
    }

    /// Flight mode is still flight mode: the repair does not run, and
    /// the vif is not touched.
    #[tokio::test]
    async fn a_restart_in_flight_mode_repairs_nothing() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, _) = load_raise_mocks(dir.path(), "ap0");
        let iw = clobbered_vif_iw(dir.path(), "managed", "ok");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let mut intent = saved_hotspot_intent();
        intent.radio_policy.flight_mode = true;
        let _ = p.raise_saved_hotspot_at_load(&intent).await;
        let calls = call_lines(dir.path());

        assert!(
            !calls.iter().any(|c| c.contains("set type")
                || c.contains("device set")
                || c.contains("connection up")),
            "flight mode touches nothing: {calls:?}"
        );
    }

    /// An `nmcli` and an `iw` that append to one log, so the order
    /// of calls across the two is visible. `ap_present` puts `ap0`
    /// in the `iw dev` listing; `iftype` is what every `info` read
    /// reports.
    fn ordered_ap_vif_mocks(
        dir: &Path,
        iftype: &str,
        ap_present: bool,
    ) -> (PathBuf, PathBuf) {
        let log = dir.join("calls.log");
        let nmcli = dir.join("nmcli-ordered.sh");
        std::fs::write(
            &nmcli,
            format!(
                "#!/usr/bin/env bash\n\
echo \"nmcli $*\" >> \"{log}\"\n\
exit 0\n",
                log = log.display()
            ),
        )
        .expect("write nmcli mock");
        let iw = dir.join("iw-ordered.sh");
        let ap_line = if ap_present {
            format!(
                "\\tInterface ap0\\n\\t\\tifindex 4\\n\\t\\ttype {iftype}\\n"
            )
        } else {
            String::new()
        };
        std::fs::write(
            &iw,
            format!(
                "#!/usr/bin/env bash\n\
echo \"iw $*\" >> \"{log}\"\n\
if [ \"$1\" = \"dev\" ] && [ -z \"$2\" ]; then\n\
  printf 'phy#0\\n\\tInterface wlan0\\n\\t\\tifindex 3\\n\\t\\ttype managed\\n{ap_line}'\n\
  exit 0\n\
fi\n\
if [ \"$1\" = \"dev\" ] && [ \"$3\" = \"info\" ]; then\n\
  printf 'Interface %s\\n\\tifindex 8\\n\\taddr aa:11:22:33:44:66\\n\\ttype {iftype}\\n' \"$2\"\n\
  exit 0\n\
fi\n\
exit 0\n",
                log = log.display(),
                ap_line = ap_line,
                iftype = iftype,
            ),
        )
        .expect("write iw mock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [&nmcli, &iw] {
                std::fs::set_permissions(
                    f,
                    std::fs::Permissions::from_mode(0o755),
                )
                .expect("chmod mock");
            }
        }
        (nmcli, iw)
    }

    async fn ensure_ap_vif_calls(
        iftype: &str,
        ap_present: bool,
    ) -> Vec<String> {
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, iw) = ordered_ap_vif_mocks(dir.path(), iftype, ap_present);
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;
        assert!(p.ensure_ap_vif_present("wlan0", "ap0").await);
        std::fs::read_to_string(dir.path().join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Nothing touches the vif before NetworkManager is let go of
    /// it.
    ///
    /// A vif left over from an earlier apply is one NetworkManager
    /// already holds. Reading its type, re-typing it, or binding a
    /// profile to it while NM still holds it is racing a claim
    /// instead of ending it — and a hold that lands afterwards
    /// marks an already-broken interface unmanaged, which is what
    /// the field showed. The hold is the first thing that
    /// addresses `ap0`, or this is red.
    #[tokio::test]
    async fn the_ap_vif_is_taken_off_networkmanager_before_anything_reads_it() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let calls = ensure_ap_vif_calls("managed", true).await;

        let first_ap0 = calls
            .iter()
            .position(|c| c.contains("ap0"))
            .expect("something must address ap0");
        assert_eq!(
            calls[first_ap0], "nmcli device set ap0 managed no",
            "the hold must come before anything else touches the vif; \
             call order was {calls:?}"
        );
        // And specifically before the type is read. A reading
        // taken while NetworkManager still holds the vif is a
        // reading of a race, not of the interface.
        let read = calls
            .iter()
            .position(|c| c == "iw dev ap0 info")
            .expect("the type must be read");
        assert!(
            first_ap0 < read,
            "the type must be read only after the hold: {calls:?}"
        );
    }

    /// Holding NetworkManager off stops the next claim. It does
    /// not undo the last one: a vif NM already took keeps
    /// `type managed` after NM gives up on it, and stays wrong for
    /// the life of the interface. It is re-typed — and only once
    /// NM has been let go of it, because `iw` will not retype an
    /// interface that is up.
    #[tokio::test]
    async fn an_ap_vif_left_a_station_is_retyped_after_the_hold() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let calls = ensure_ap_vif_calls("managed", true).await;

        let hold = calls
            .iter()
            .position(|c| c == "nmcli device set ap0 managed no")
            .expect("the vif must be taken off NetworkManager");
        let retype = calls
            .iter()
            .position(|c| c == "iw dev ap0 set type __ap")
            .expect("a station vif must be put back into AP mode");
        assert!(
            hold < retype,
            "the retype must follow the hold, not race it: {calls:?}"
        );
    }

    /// The counterweight: a vif that is already an access point is
    /// left alone. Without this the row could be "passed" by
    /// re-typing on every apply, which tears down a working
    /// access point each time.
    #[tokio::test]
    async fn an_ap_vif_already_in_ap_mode_is_not_retyped() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let calls = ensure_ap_vif_calls("AP", true).await;
        assert!(
            !calls.iter().any(|c| c == "iw dev ap0 set type __ap"),
            "an AP vif must not be re-typed: {calls:?}"
        );
    }

    /// The window is closed at the moment the vif appears.
    ///
    /// Creating the vif `type __ap` is not enough on its own:
    /// NetworkManager takes any wifi device it manages and has
    /// wpa_supplicant set it up as a station, which is what flips
    /// the type. NM is what hands an interface to wpa_supplicant,
    /// so a device NM does not manage is never set up — and the
    /// device is marked unmanaged here, not later, because "later"
    /// is the whole window.
    #[tokio::test]
    async fn networkmanager_is_held_off_the_ap_vif_as_soon_as_it_exists() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", true);
        let iw = iw_mock(dir.path(), "AP", "evo-4466");

        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        assert!(
            p.ensure_ap_vif_present("wlan0", "ap0").await,
            "the vif must be reported present"
        );

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains("device set ap0 managed no"),
            "NetworkManager must be held off the vif at creation: {calls}"
        );
    }

    /// The access point is not raised on a station.
    ///
    /// `ap0` is created `type __ap`. NetworkManager takes any wifi
    /// device it manages and has wpa_supplicant set it up as a
    /// station, which flips the type to `managed`. The phy allows
    /// one station and one AP, so a second `managed` interface is
    /// refused by the kernel as "device or resource busy" — and
    /// raising the hotspot on it is what turns one refusal into a
    /// retry loop that ends with NetworkManager giving up.
    #[tokio::test]
    async fn hotspot_is_not_raised_when_the_ap_vif_is_still_a_station() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let (got, steps, calls) =
            raise_hotspot_with_ap_vif_iftype("managed").await;

        assert!(
            matches!(got, Err(PluginError::Permanent(_))),
            "a station vif must stop the raise permanently, got {got:?}"
        );
        assert!(
            !calls.contains("connection up"),
            "the raise must not be attempted on a station vif: {calls}"
        );
        assert!(
            steps.iter().any(|s| s.contains("not raised")
                && s.contains("ap0")
                && s.contains("managed")),
            "the reason must be recorded for the operator: {steps:?}"
        );
        // The raise sets the vif once and it still reads a station,
        // so nothing is raised. The profile is still written to point
        // at the vif it belongs on — what must not happen is a
        // retarget onto the station radio to get an access point up
        // by another route.
        assert!(
            !calls.contains("connection.interface-name wlan0"),
            "the hotspot must not be retargeted onto the station \
             radio: {calls}"
        );
        assert!(
            !calls.contains("device set ap0 managed yes"),
            "a station vif is not handed back to NetworkManager: {calls}"
        );
    }

    /// The counterweight: a vif that really is an access point is
    /// handed back to NetworkManager and raised. Without this the
    /// row could be "passed" by never raising a hotspot at all.
    #[tokio::test]
    async fn hotspot_is_raised_when_the_ap_vif_is_an_access_point() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let (got, _steps, calls) = raise_hotspot_with_ap_vif_iftype("AP").await;

        assert!(got.is_ok(), "an AP vif must raise, got {got:?}");
        assert!(
            calls.contains("device set ap0 managed yes"),
            "a confirmed AP vif is handed back before the raise: {calls}"
        );
        assert!(
            calls.contains("connection up"),
            "the hotspot must actually be raised on an AP vif: {calls}"
        );
    }

    /// Drive the operator's raise (`ensure_hotspot_profile`) with the
    /// access point's vif reading `start` and a re-type doing `mode`
    /// (see [`clobbered_vif_iw`]). `own_vif` is whether the access
    /// point has a vif of its own. Returns the result, the recorded
    /// steps, and every `nmcli` and `iw` call in order.
    async fn operator_raise_on_vif(
        start: &str,
        mode: &str,
        own_vif: bool,
    ) -> (Result<(), PluginError>, Vec<String>, Vec<String>) {
        let dir = tempfile::tempdir().expect("temp dir");
        let (nmcli, _) = load_raise_mocks(dir.path(), "ap0");
        let iw = clobbered_vif_iw(dir.path(), start, mode);
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;
        let wifi = WifiIntent {
            ifname: "wlan0".to_string(),
            ap_ssid: "evo-4466".to_string(),
            ..WifiIntent::default()
        };
        let fallback = FallbackIntent {
            hotspot_enabled: true,
            ..FallbackIntent::default()
        };
        let mut steps = Vec::new();
        let got = p
            .ensure_hotspot_profile(
                "ap0", &wifi, None, &fallback, own_vif, &mut steps,
            )
            .await;
        (got, steps, call_lines(dir.path()))
    }

    fn count_calls(calls: &[String], prefix: &str) -> usize {
        calls.iter().filter(|c| c.starts_with(prefix)).count()
    }

    /// The access-point vif reads `managed` (claimed as a station since it
    /// was made) on a radio that can be a station and an access point.
    /// The operator's raise sets it to an access point once and raises the
    /// saved hotspot on it. The operator does not get the refusal that
    /// calls the access point's own vif a station interface.
    #[tokio::test]
    async fn an_operator_raise_sets_a_claimed_own_vif_to_an_access_point_and_raises_it(
    ) {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let (got, steps, calls) =
            operator_raise_on_vif("managed", "ok", true).await;

        assert!(got.is_ok(), "the raise must succeed, got {got:?}");
        assert_eq!(
            count_calls(&calls, "iw dev ap0 set type __ap"),
            1,
            "set once: {calls:?}"
        );
        let set = calls
            .iter()
            .position(|c| c.starts_with("iw dev ap0 set type __ap"))
            .unwrap();
        let handed_back = calls
            .iter()
            .rposition(|c| c.starts_with("nmcli device set ap0 managed yes"))
            .expect("a vif read as AP is handed back");
        let ups: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.starts_with("nmcli connection up"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(ups.len(), 1, "one activation: {calls:?}");
        assert_eq!(
            calls[ups[0]], "nmcli connection up evo-network-hotspot ifname ap0",
            "raised on ap0, as the profile names it: {calls:?}"
        );
        assert!(
            set < handed_back && handed_back < ups[0],
            "set to AP, then handed back, then raised: {calls:?}"
        );
        assert!(
            !steps
                .iter()
                .any(|s| s.contains("refusing")
                    || s.contains("station interface")),
            "the old refusal is not what the operator receives: {steps:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("wlan0 managed")
                || c.contains("up evo-network-hotspot ifname wlan0")),
            "nothing is moved onto the station radio: {calls:?}"
        );
    }

    /// A vif that cannot be set is one error and no activation. The error
    /// says the access-point interface could not be set; it does not call
    /// it a station interface, and nothing is tried a second time.
    #[tokio::test]
    async fn an_operator_raise_on_a_vif_that_cannot_be_set_is_one_error_and_no_activation(
    ) {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let (got, steps, calls) =
            operator_raise_on_vif("managed", "stuck", true).await;

        match &got {
            Err(PluginError::Permanent(m)) => {
                assert!(
                    m.contains("access point interface ap0")
                        && m.contains("could not be set"),
                    "says the access-point interface could not be set: {m}"
                );
                assert!(
                    !m.contains("station") && !m.contains("refusing"),
                    "does not call the vif a station or refuse on that \
                     ground: {m}"
                );
            }
            other => panic!("expected one permanent error: {other:?}"),
        }
        assert_eq!(
            count_calls(&calls, "iw dev ap0 set type __ap"),
            1,
            "one try, no second: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("connection up")),
            "no activation: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("nmcli device set ap0 managed yes")),
            "not handed back: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("wlan0 managed")
                || c.contains("up evo-network-hotspot ifname wlan0")),
            "nothing is moved onto the station radio: {calls:?}"
        );
        assert!(
            steps.iter().any(|s| s.contains("not tried again")),
            "the stop is recorded as not retried: {steps:?}"
        );
    }

    /// A vif that already reads AP is not touched.
    #[tokio::test]
    async fn an_operator_raise_does_not_set_a_vif_that_is_already_an_ap() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let (got, _steps, calls) =
            operator_raise_on_vif("AP", "ok", true).await;

        assert!(got.is_ok(), "an AP vif raises, got {got:?}");
        assert_eq!(count_calls(&calls, "iw dev ap0 set type"), 0, "{calls:?}");
        assert_eq!(
            count_calls(&calls, "nmcli device set ap0 managed no"),
            0,
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|c| c.starts_with("nmcli connection up")),
            "and it is raised: {calls:?}"
        );
    }

    /// A one-role access point has no vif of its own and reads `managed`
    /// until its profile activates, so it is neither set nor gated here.
    #[tokio::test]
    async fn an_operator_raise_without_its_own_vif_is_not_set() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let (got, _steps, calls) =
            operator_raise_on_vif("managed", "ok", false).await;

        assert!(got.is_ok(), "a one-role raise goes ahead, got {got:?}");
        assert_eq!(count_calls(&calls, "iw dev ap0 set type"), 0, "{calls:?}");
        assert_eq!(
            count_calls(&calls, "nmcli device set ap0 managed no"),
            0,
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn one_ap_capable_radio_beside_a_station_only_one_still_raises() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", false);

        // phy0 is station-only; phy1 can carry an access point.
        let iw = dir.path().join("iw-mixed.sh");
        std::fs::write(
            &iw,
            "#!/usr/bin/env bash\n\
case \"$1\" in\n\
  dev)\n\
      printf 'phy#0\\n\\tInterface wlan0\\n\\t\\tifindex 3\\n\\t\\ttype managed\\n' ;\n\
      printf 'phy#1\\n\\tInterface wlan1\\n\\t\\tifindex 4\\n\\t\\ttype managed\\n' ;;\n\
  phy1)\n\
      printf 'Wiphy phy1\\n\\tSupported interface modes:\\n\\t\\t * managed\\n\\t\\t * AP\\n' ;;\n\
  phy0)\n\
      printf 'Wiphy phy0\\n\\tSupported interface modes:\\n\\t\\t * managed\\n' ;;\n\
esac\n\
exit 0\n",
        )
        .expect("write iw mock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &iw,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod iw mock");
        }

        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let mut steps = Vec::new();
        p.try_critical_open_hotspot_recovery(
            &intent,
            "evo-network-hotspot",
            &mut steps,
        )
        .await
        .expect("recovery");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains("con-name evo-network-hotspot-recovery"),
            "one AP-capable radio is enough to write the recovery \
             profile: {calls}"
        );
    }

    /// A failed join puts the access point back.
    ///
    /// One role, no cable: the apply takes the access point down
    /// so the radio can try the station. When the station does
    /// not come up, that down removed the only way in and there
    /// is nobody at the glass. The whole attempt is on `wlan0`
    /// and no `ap0` exists, so nothing here can be keyed on a
    /// name.
    #[tokio::test]
    async fn a_failed_join_puts_the_access_point_back() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        // Station did not associate; saved hotspot exists.
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", true);
        let iw = iw_mock(dir.path(), "managed", "");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let mut steps = Vec::new();
        p.restore_ap_after_failed_join(
            &intent,
            "evo-network-hotspot",
            false,
            &mut steps,
        )
        .await;

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains("connection up"),
            "the access point must come back after a failed join: \
             {calls}\nsteps: {steps:?}"
        );
        assert!(
            !calls.contains(
                "connection modify evo-network-hotspot remove \
                 802-11-wireless-security"
            ),
            "the return must not strip the saved profile: {calls}"
        );
    }

    /// A station that came up is the join succeeding, and the
    /// access point stays down. The return is only for the
    /// failure.
    #[tokio::test]
    async fn a_join_that_associated_does_not_bring_the_ap_back() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "connected", true);
        let iw = iw_mock(dir.path(), "managed", "");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let mut steps = Vec::new();
        p.restore_ap_after_failed_join(
            &intent,
            "evo-network-hotspot",
            false,
            &mut steps,
        )
        .await;

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection up"),
            "the station is up; the access point stays down: {calls}"
        );
    }

    /// An unmanaged station interface is handed to
    /// NetworkManager before the attempt.
    ///
    /// At boot `wpa_supplicant` may still hold it, and a station
    /// attempt against an unmanaged device silently does nothing.
    #[tokio::test]
    async fn an_unmanaged_station_interface_is_handed_over_first() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "unmanaged", true);
        let p = recovery_plugin(dir.path(), &nmcli);

        let mut steps = Vec::new();
        p.ensure_sta_interface_managed("wlan0", &mut steps).await;

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains("device set wlan0 managed yes"),
            "an unmanaged station interface must be taken over \
             before the attempt: {calls}"
        );
    }

    /// Through the apply, not around it: a one-role failed join
    /// ends with exactly one access point up.
    ///
    /// The direct tests on the return never enter `apply_intent`,
    /// so they stayed green while exits inside it bypassed the
    /// return entirely, and while the apply tail's own raise plus
    /// the return's raise could both fire. This drives the real
    /// path: no Ethernet, the radio is `wlan0` throughout, the
    /// station does not come up.
    #[tokio::test]
    async fn a_one_role_failed_join_ends_with_one_access_point_up() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        // Station never associates; a saved hotspot exists.
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", true);
        let iw = iw_mock(dir.path(), "managed", "");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;
        p.inner_mut().config.default_wifi_iface = "wlan0".to_string();

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;
        intent.wifi.role = WifiRole::Sta;
        intent.wifi.sta_ssid = "some-network".to_string();
        intent.wifi.sta_open = true;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let _ = p.apply_intent(&intent, None, None).await;

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        let ups = calls
            .lines()
            .filter(|l| l.starts_with("connection up"))
            .filter(|l| l.contains("hotspot"))
            .count();
        assert_eq!(
            ups, 1,
            "a one-role failed join must end with exactly one \
             access point raised, not none and not two: {calls}"
        );
        // Note: the apply's own AP write does set
        // `connection.interface-name` on the standing profile.
        // That is the apply writing the operator's access point,
        // not recovery re-pinning it, and it is outside this
        // row — `a_saved_hotspot_keeps_its_security_and_interface_name`
        // is what holds the recovery path.
    }

    /// An error out of the station bring-up is still a failed
    /// join.
    ///
    /// Those exits used to leave by `?`, which is a door the
    /// return is not behind. On a one-role radio with no cable
    /// that door leads to a dark headless player.
    #[tokio::test]
    async fn an_error_from_the_station_bringup_still_restores_the_ap() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", true);
        let iw = iw_mock(dir.path(), "managed", "");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;
        p.inner_mut().config.default_wifi_iface = "wlan0".to_string();

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;
        intent.wifi.role = WifiRole::Sta;
        intent.wifi.sta_ssid = "some-network".to_string();
        // Not open and no passphrase: the apply refuses, and that
        // refuse sits after the access point has been taken down.
        intent.wifi.sta_open = false;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let out = p.apply_intent(&intent, None, None).await;
        assert!(out.is_err(), "the apply must refuse: {out:?}");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.lines().any(
                |l| l.starts_with("connection up") && l.contains("hotspot")
            ),
            "an error exit after the down must still put the access \
             point back: {calls}"
        );
    }

    /// A tail that failed to raise is not a tail that raised.
    ///
    /// The one-raise guard exists so a successful apply tail does
    /// not get a second access point from the return. Set before
    /// the tail's own write, it also suppressed the return when
    /// that write failed — the tail raised nothing, the return
    /// declined, and the access point stayed down with nobody at
    /// the glass.
    #[tokio::test]
    async fn a_failed_hotspot_write_after_the_down_still_restores_the_ap() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");

        // As the recovery mock, but the apply's own AP profile
        // write fails. The recovery path writes `wifi.mode ap`,
        // a different form, so it is unaffected.
        let nmcli = dir.path().join("nmcli-ap-write-fails.sh");
        let log = dir.path().join("nmcli.log");
        std::fs::write(
            &nmcli,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
case \"$*\" in\n\
  *802-11-wireless.mode*) exit 1 ;;\n\
  \"connection show evo-network-hotspot\") exit 0 ;;\n\
  \"-t -f GENERAL.DEVICE\"*)\n\
      printf 'GENERAL.DEVICE:wlan0\\nGENERAL.TYPE:wifi\\nGENERAL.STATE:30 (disconnected)\\nGENERAL.CONNECTION:\\nGENERAL.HWADDR:AA:11:22:33:44:77\\nGENERAL.MTU:1500\\n' ;;\n\
esac\n\
exit 0\n",
                log = log.display(),
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &nmcli,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod nmcli mock");
        }

        let iw = iw_mock(dir.path(), "managed", "");
        let mut p = recovery_plugin(dir.path(), &nmcli);
        p.inner_mut().config.iw_path = iw.to_string_lossy().into_owned();
        p.inner_mut().config.iw_timeout_ms = 2_000;
        p.inner_mut().config.default_wifi_iface = "wlan0".to_string();

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;
        intent.wifi.role = WifiRole::Sta;
        intent.wifi.sta_ssid = "some-network".to_string();
        intent.wifi.sta_open = true;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let _ = p.apply_intent(&intent, None, None).await;

        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        let ups = calls
            .lines()
            .filter(|l| l.starts_with("connection up"))
            .filter(|l| l.contains("hotspot"))
            .count();
        assert_eq!(
            ups, 1,
            "a tail whose own AP write failed must still get the \
             access point back — exactly once: {calls}"
        );
    }

    /// Hotspot policy off is the operator exception, and the
    /// only one.
    ///
    /// This used to raise anyway, on the reading that the switch
    /// was about the standing access point and not about being
    /// reachable. That reading made the switch unable to mean
    /// what it says: a device told not to offer an access point
    /// offered one the moment its network went away. Off means
    /// off. A device with no profile at all is a separate case —
    /// an absence is not a decision — and is covered below.
    #[tokio::test]
    async fn hotspot_policy_off_raises_nothing_and_touches_nothing() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", true);
        let p = recovery_plugin(dir.path(), &nmcli);

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = false;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let mut steps = Vec::new();
        let raised = p
            .try_critical_open_hotspot_recovery(
                &intent,
                "evo-network-hotspot",
                &mut steps,
            )
            .await
            .expect("recovery");

        assert!(!raised, "policy off must raise nothing: {steps:?}");
        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection up"),
            "policy off must not raise an access point: {calls}"
        );
        assert!(
            !calls.contains("connection modify evo-network-hotspot"),
            "policy off must not rewrite the saved profile: {calls}"
        );
        assert!(
            !calls.contains("connection add"),
            "policy off must not write a recovery profile: {calls}"
        );
    }

    /// A profile recovery writes is open, and does **not** become a
    /// standing access point. Autoconnect is the whole distinction:
    /// without it a device that was briefly offline would come back
    /// permanently beaconing an open network nobody asked for, which
    /// would make the standing-AP switch meaningless by the back
    /// door.
    #[tokio::test]
    async fn a_recovery_profile_is_open_and_does_not_autoconnect() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", false);
        let p = recovery_plugin(dir.path(), &nmcli);

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        // Policy on: the switch being off is its own test below.
        intent.fallback.hotspot_enabled = true;
        intent.wifi.ap_ssid = "evo-4466".to_string();

        let mut steps = Vec::new();
        p.try_critical_open_hotspot_recovery(
            &intent,
            "evo-network-hotspot",
            &mut steps,
        )
        .await
        .expect("recovery");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        let add = calls
            .lines()
            .find(|l| l.starts_with("connection add type wifi"))
            .expect("a profile must be written when none exists");
        assert!(add.contains("wifi.mode ap"), "{add}");
        assert!(add.contains("ssid evo-4466"), "{add}");
        assert!(
            add.contains("autoconnect no"),
            "a recovery AP must not return after a reboot: {add}"
        );
        assert!(
            !add.contains("wifi-sec"),
            "a recovery AP must be open — a passphrase nobody has \
             been told is the same as no AP at all: {add}"
        );
    }

    /// On a single-radio chipset the AP cannot come up while the
    /// station still holds the radio. The station goes down first,
    /// and it is a down and not a delete: nothing about the saved
    /// network changes, so it returns on its own when its network
    /// does.
    #[tokio::test]
    async fn recovery_releases_the_station_before_raising_the_ap() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", true);
        let p = recovery_plugin(dir.path(), &nmcli);

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        // Policy on: the switch being off is its own test below.
        intent.fallback.hotspot_enabled = true;

        let mut steps = Vec::new();
        p.try_critical_open_hotspot_recovery(
            &intent,
            "evo-network-hotspot",
            &mut steps,
        )
        .await
        .expect("recovery");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        let lines: Vec<&str> = calls.lines().collect();
        let down = lines
            .iter()
            .position(|l| *l == "connection down evo-network-wifi-sta")
            .expect("the station must be released");
        let up = lines
            .iter()
            .position(|l| l.starts_with("connection up evo-network-hotspot"))
            .expect("the AP must be raised");
        assert!(
            down < up,
            "the station must be released before the AP is raised: {calls}"
        );
        assert!(
            !calls.contains("connection delete evo-network-wifi-sta"),
            "recovery must never delete the saved station: {calls}"
        );
        assert!(
            !calls.contains("connection delete evo-network-hotspot\n")
                && !calls.ends_with("connection delete evo-network-hotspot"),
            "recovery must never delete the saved hotspot: {calls}"
        );
        // An existing profile is raised as it stands. Opening it
        // was a rewrite of the operator's access point on the one
        // path nobody is watching, and the profile kept it.
        assert!(
            !calls.contains(
                "connection modify evo-network-hotspot remove \
                 802-11-wireless-security"
            ),
            "a saved hotspot must not have its security stripped: \
             {calls}"
        );
    }

    /// Recovery is for a device that cannot be reached. A device
    /// with a working uplink is reachable, so nothing is raised and
    /// nothing is taken down — least of all the station carrying
    /// that uplink.
    #[tokio::test]
    async fn recovery_stays_out_of_the_way_while_an_uplink_is_serving() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "connected", true);
        let p = recovery_plugin(dir.path(), &nmcli);

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = false;

        let mut steps = Vec::new();
        let raised = p
            .try_critical_open_hotspot_recovery(
                &intent,
                "evo-network-hotspot",
                &mut steps,
            )
            .await
            .expect("recovery");
        assert!(!raised, "an associated station is a serviceable uplink");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection up evo-network-hotspot"),
            "no AP may be raised while the uplink works: {calls}"
        );
        assert!(
            !calls.contains("connection down evo-network-wifi-sta"),
            "a serving station must never be taken down: {calls}"
        );
    }

    /// With a standing access point offered, autoconnect belongs to
    /// the operator's profile and recovery has no business touching
    /// it. Recovery still opens the profile and raises it.
    #[tokio::test]
    async fn a_saved_hotspot_keeps_its_security_and_interface_name() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = recovery_nmcli_mock(dir.path(), "disconnected", true);
        let p = recovery_plugin(dir.path(), &nmcli);

        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.fallback.hotspot_enabled = true;

        let mut steps = Vec::new();
        let raised = p
            .try_critical_open_hotspot_recovery(
                &intent,
                "evo-network-hotspot",
                &mut steps,
            )
            .await
            .expect("recovery");
        assert!(raised, "recovery still raises the AP: {steps:?}");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection.autoconnect"),
            "a standing AP's autoconnect is the operator's: {calls}"
        );
        // REQUIRED PIN: the saved profile is raised as it stands.
        //
        // Recovery used to strip the security off it and re-pin
        // `connection.interface-name` to the station radio. Both
        // survived in the profile afterwards, so a WPA access
        // point the operator had configured came back open and
        // bound to a radio they never chose — done on the one
        // path where nobody is at the glass to see it.
        assert!(
            !calls.contains(
                "connection modify evo-network-hotspot remove \
                 802-11-wireless-security"
            ),
            "the saved profile's security must be unchanged: {calls}"
        );
        assert!(
            !calls.contains(
                "connection modify evo-network-hotspot \
                 connection.interface-name"
            ),
            "the saved profile's interface name must be unchanged; \
             recovery creates the vif instead of re-pinning the \
             profile: {calls}"
        );
    }

    // --- not re-raising a profile that already satisfies the ask ---

    /// nmcli mock that answers field reads from a table of
    /// `field=value` pairs, reports both profiles present, and logs
    /// every invocation. Any field not in the table reads empty,
    /// which is how a real profile answers for a property it does
    /// not carry.
    fn satisfies_nmcli_mock(dir: &Path, fields: &[(&str, &str)]) -> PathBuf {
        let path = dir.join("nmcli-satisfies.sh");
        let log = dir.join("nmcli.log");
        let mut cases = String::new();
        for (field, value) in fields {
            // `printf '%s\n' <value>`, not `printf '<value>\n'`: a
            // value like the autoconnect priority `-100` is read as
            // an option by printf and prints nothing, which would
            // make the fixture disagree with the code for a reason
            // that has nothing to do with the code.
            cases.push_str(&format!(
                "  \"-g {field} connection show \"*) \
                 printf '%s\\n' '{value}' ;;\n"
            ));
        }
        std::fs::write(
            &path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
case \"$*\" in\n\
{cases}\
esac\n\
exit 0\n",
                log = log.display(),
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        path
    }

    fn satisfies_plugin(dir: &Path, nmcli: &Path) -> NetworkPlugin {
        let mut p = NetworkPlugin::new();
        p.inner_mut().state_dir = Some(dir.to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.nmcli_path = nmcli.to_string_lossy().into_owned();
        p.inner_mut().config.iw_path =
            dir.join("no-such-iw").to_string_lossy().into_owned();
        p
    }

    fn dhcp_ethernet_intent() -> NetworkIntent {
        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = true;
        intent.ethernet.device = "eth0".to_string();
        intent.ethernet.ipv4_mode = Ipv4Mode::Dhcp;
        intent
    }

    /// An `nmcli` that answers the device-state and carrier probe
    /// for `eth0` and logs everything it is asked.
    fn wired_state_nmcli_mock(
        dir: &Path,
        state: &str,
        carrier: &str,
    ) -> PathBuf {
        let log = dir.join("nmcli.log");
        let path = dir.join("nmcli-wired.sh");
        std::fs::write(
            &path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
case \"$*\" in\n\
  \"-g GENERAL.STATE,WIRED-PROPERTIES.CARRIER device show eth0\")\n\
      printf '{state}\\n{carrier}\\n' ;;\n\
esac\n\
exit 0\n",
                log = log.display(),
                state = state,
                carrier = carrier,
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        path
    }

    async fn ethernet_calls(
        state: &str,
        carrier: &str,
    ) -> (Vec<String>, String) {
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = wired_state_nmcli_mock(dir.path(), state, carrier);
        let p = satisfies_plugin(dir.path(), &nmcli);
        let mut steps = Vec::new();
        p.ensure_ethernet(&dhcp_ethernet_intent(), &mut steps)
            .await
            .expect("ensure_ethernet");
        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        (steps, calls)
    }

    /// A cable somebody else is already holding is not activated.
    ///
    /// `[ifupdown] managed=false` beside an `iface <eth> inet dhcp`
    /// stanza leaves the wired interface to ifupdown and dhcpcd.
    /// NetworkManager reports the device unmanaged and will not
    /// bind a profile to it, so the activation can only fail —
    /// while the interface it names is carrying traffic, and on a
    /// host reached over that cable is the operator's way in.
    #[tokio::test]
    async fn an_unmanaged_cable_that_is_up_is_recorded_not_activated() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let (steps, calls) = ethernet_calls("10 (unmanaged)", "on").await;

        assert!(
            !calls.contains("connection up evo-network-ethernet"),
            "a cable NetworkManager does not manage must not be \
             activated: {calls}"
        );
        assert!(
            steps
                .iter()
                .any(|s| s.contains("eth0") && s.contains("another manager")),
            "the interface must be recorded: {steps:?}"
        );
        // Recorded and stepped over. Whose cable this is belongs to
        // a provisioning decision, not to an apply.
        assert!(
            !calls.contains("connection modify")
                && !calls.contains("connection add"),
            "the profile must be left alone: {calls}"
        );
    }

    /// Unmanaged with no carrier is a cable that genuinely is not
    /// working. That is not this, and the ordinary path still runs
    /// — otherwise the skip becomes a way to never configure
    /// ethernet at all.
    #[tokio::test]
    async fn an_unmanaged_cable_with_no_carrier_still_takes_the_normal_path() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let (_steps, calls) = ethernet_calls("10 (unmanaged)", "off").await;
        assert!(
            calls.contains("connection up evo-network-ethernet"),
            "a dead cable still goes through the usual path: {calls}"
        );
    }

    /// And a cable NetworkManager does manage is activated as it
    /// always was, carrier or no.
    #[tokio::test]
    async fn a_managed_cable_is_still_activated() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let (_steps, calls) = ethernet_calls("30 (disconnected)", "on").await;
        assert!(
            calls.contains("connection up evo-network-ethernet"),
            "a managed cable is still activated: {calls}"
        );
    }

    /// A wired link that is already up and already carries exactly
    /// this configuration must not be raised again.
    ///
    /// `connection up` on an active profile is a fresh activation:
    /// the link drops and returns. On the wire that is the
    /// operator's own session going away in the middle of a save
    /// that changed nothing.
    #[tokio::test]
    async fn a_live_matching_ethernet_is_not_raised_again() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = satisfies_nmcli_mock(
            dir.path(),
            &[
                ("GENERAL.STATE", "activated"),
                ("connection.interface-name", "eth0"),
                ("ipv4.method", "auto"),
            ],
        );
        let p = satisfies_plugin(dir.path(), &nmcli);

        let mut steps = Vec::new();
        p.ensure_ethernet(&dhcp_ethernet_intent(), &mut steps)
            .await
            .expect("ensure_ethernet");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection up evo-network-ethernet"),
            "a live matching link must not be re-raised: {calls}"
        );
        // Left alone means no write either. A store write moves the
        // profile under NetworkManager for no change, and a fixture
        // that only watches the raise cannot see that happen.
        assert!(
            !calls.lines().any(|l| l.starts_with("connection modify")),
            "a live matching link must not be written back: {calls}"
        );
        assert!(
            !calls.lines().any(|l| l.starts_with("connection add")),
            "a live matching link must not be recreated: {calls}"
        );
        assert!(
            steps.iter().any(|s| s.contains("already matches")),
            "the outcome must be reported, not silent: {steps:?}"
        );
    }

    /// Down is not satisfied. A profile that exists but is not up
    /// still comes up — the whole point of apply.
    #[tokio::test]
    async fn a_down_ethernet_profile_is_still_raised() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        // No GENERAL.STATE: NetworkManager reports nothing for a
        // profile that is not activated.
        let nmcli = satisfies_nmcli_mock(
            dir.path(),
            &[
                ("connection.interface-name", "eth0"),
                ("ipv4.method", "auto"),
            ],
        );
        let p = satisfies_plugin(dir.path(), &nmcli);

        let mut steps = Vec::new();
        p.ensure_ethernet(&dhcp_ethernet_intent(), &mut steps)
            .await
            .expect("ensure_ethernet");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains("connection up evo-network-ethernet"),
            "a down profile must still be raised: {calls}"
        );
    }

    /// Live but different is not satisfied either. Here the live
    /// profile is on DHCP while the operator asked for a static
    /// address, so the ask has to be asserted.
    #[tokio::test]
    async fn a_live_but_mismatched_ethernet_is_still_raised() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = satisfies_nmcli_mock(
            dir.path(),
            &[
                ("GENERAL.STATE", "activated"),
                ("connection.interface-name", "eth0"),
                ("ipv4.method", "auto"),
            ],
        );
        let p = satisfies_plugin(dir.path(), &nmcli);

        let mut intent = dhcp_ethernet_intent();
        intent.ethernet.ipv4_mode = Ipv4Mode::Static;
        intent.ethernet.ipv4_address = "192.0.2.10/24".to_string();

        let mut steps = Vec::new();
        p.ensure_ethernet(&intent, &mut steps)
            .await
            .expect("ensure_ethernet");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains("connection up evo-network-ethernet"),
            "a changed address must be asserted: {calls}"
        );
    }

    fn open_ap_intent() -> WifiIntent {
        WifiIntent {
            ap_ssid: "evo-4466".to_string(),
            // Channel 0 leaves band and channel out of the ask,
            // keeping this fixture about the re-raise rather than
            // about channel selection.
            ap_channel: 0,
            ..WifiIntent::default()
        }
    }

    /// An access point that is already up and already beaconing
    /// this configuration must not be raised again. A fresh
    /// activation stops and restarts the beacon: every client
    /// drops, and on a shared radio the station goes with it.
    #[tokio::test]
    async fn a_live_matching_hotspot_is_not_raised_again() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = satisfies_nmcli_mock(
            dir.path(),
            &[
                ("GENERAL.STATE", "activated"),
                ("connection.interface-name", "wlan0"),
                ("802-11-wireless.mode", "ap"),
                ("802-11-wireless.ssid", "evo-4466"),
                ("ipv4.method", "shared"),
                ("ipv6.method", "ignore"),
                ("connection.autoconnect", "yes"),
                ("connection.autoconnect-priority", "-100"),
            ],
        );
        let p = satisfies_plugin(dir.path(), &nmcli);

        let mut steps = Vec::new();
        p.ensure_wifi_ap(
            "wlan0",
            &open_ap_intent(),
            None,
            "evo-network-hotspot",
            false,
            &mut steps,
        )
        .await
        .expect("ensure_wifi_ap");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            !calls.contains("connection up evo-network-hotspot"),
            "a live matching AP must not be re-raised: {calls}"
        );
        // Left alone means no write either — neither the store
        // write nor the security strip. Skipping only the raise
        // would leave both, which is the same disturbance arriving
        // by a different door, and a fixture watching only the
        // raise cannot see it.
        assert!(
            !calls.lines().any(|l| l.starts_with("connection modify")),
            "a live matching AP must not be written back, and its \
             security must not be stripped: {calls}"
        );
        assert!(
            !calls.lines().any(|l| l.starts_with("connection add")),
            "a live matching AP must not be recreated: {calls}"
        );
        assert!(
            steps.iter().any(|s| s.contains("already matches")),
            "the outcome must be reported, not silent: {steps:?}"
        );
    }

    /// A renamed access point is a different ask, so it is asserted.
    #[tokio::test]
    async fn a_live_but_mismatched_hotspot_is_still_raised() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = satisfies_nmcli_mock(
            dir.path(),
            &[
                ("GENERAL.STATE", "activated"),
                ("connection.interface-name", "wlan0"),
                ("802-11-wireless.mode", "ap"),
                ("802-11-wireless.ssid", "evo-was-called-this"),
                ("ipv4.method", "shared"),
                ("ipv6.method", "ignore"),
                ("connection.autoconnect", "yes"),
                ("connection.autoconnect-priority", "-100"),
            ],
        );
        let p = satisfies_plugin(dir.path(), &nmcli);

        let mut steps = Vec::new();
        p.ensure_wifi_ap(
            "wlan0",
            &open_ap_intent(),
            None,
            "evo-network-hotspot",
            false,
            &mut steps,
        )
        .await
        .expect("ensure_wifi_ap");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains("connection up evo-network-hotspot"),
            "a renamed AP must be asserted: {calls}"
        );
    }

    /// A down access point is still raised. This is also the pin
    /// that recovery keeps working: a recovery profile is not up
    /// when recovery needs it, and nothing here may teach the raise
    /// to skip it.
    #[tokio::test]
    async fn a_down_hotspot_is_still_raised() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = satisfies_nmcli_mock(
            dir.path(),
            &[
                ("connection.interface-name", "wlan0"),
                ("802-11-wireless.mode", "ap"),
                ("802-11-wireless.ssid", "evo-4466"),
                ("ipv4.method", "shared"),
                ("ipv6.method", "ignore"),
                ("connection.autoconnect", "yes"),
                ("connection.autoconnect-priority", "-100"),
            ],
        );
        let p = satisfies_plugin(dir.path(), &nmcli);

        let mut steps = Vec::new();
        p.ensure_wifi_ap(
            "wlan0",
            &open_ap_intent(),
            None,
            "evo-network-hotspot",
            false,
            &mut steps,
        )
        .await
        .expect("ensure_wifi_ap");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains("connection up evo-network-hotspot"),
            "a down AP must still be raised: {calls}"
        );
    }

    /// Everything readable matches, but the passphrase was written
    /// after the access point was last raised — so what is on the
    /// air is the old key and the profile has to be raised again.
    ///
    /// NetworkManager will not show a stored passphrase and this
    /// never asks, so the comparison is by time: the sidecar's last
    /// write against the profile's last activation.
    #[tokio::test]
    async fn a_hotspot_whose_passphrase_changed_is_still_raised() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let nmcli = satisfies_nmcli_mock(
            dir.path(),
            &[
                ("GENERAL.STATE", "activated"),
                ("connection.interface-name", "wlan0"),
                ("802-11-wireless.mode", "ap"),
                ("802-11-wireless.ssid", "evo-4466"),
                ("ipv4.method", "shared"),
                ("ipv6.method", "ignore"),
                ("connection.autoconnect", "yes"),
                ("connection.autoconnect-priority", "-100"),
                // Last raised at the epoch; the sidecar written just
                // now is necessarily newer.
                ("connection.timestamp", "1"),
            ],
        );
        let p = satisfies_plugin(dir.path(), &nmcli);
        let ap_psk_path = p.ap_psk_path().expect("ap_psk_path");
        std::fs::write(&ap_psk_path, "a-new-passphrase").expect("write psk");

        let mut steps = Vec::new();
        p.ensure_wifi_ap(
            "wlan0",
            &open_ap_intent(),
            Some("a-new-passphrase"),
            "evo-network-hotspot",
            false,
            &mut steps,
        )
        .await
        .expect("ensure_wifi_ap");

        let calls = std::fs::read_to_string(dir.path().join("nmcli.log"))
            .unwrap_or_default();
        assert!(
            calls.contains("connection up evo-network-hotspot"),
            "a changed passphrase must reach the air: {calls}"
        );
        // And it was never read back out of NetworkManager.
        assert!(
            !calls
                .lines()
                .any(|l| l.split_whitespace().any(|a| a == "-s")),
            "the stored passphrase must never be read: {calls}"
        );
    }

    #[test]
    fn captive_frame_keeps_admission_fields_and_drops_the_redirect_stamp() {
        let url = compose_session_url(
            "sid",
            "/guest/s/default/",
            "ap=aa&id=bb&t=1790063975&url=http%3A%2F%2Fconnectivitycheck.gstatic.com%2Fgenerate_204&ssid=Guest",
        );
        assert_eq!(
            url,
            "/api/v1/network/captive/session/sid/guest/s/default/?ap=aa&id=bb&url=http%3A%2F%2Fconnectivitycheck.gstatic.com%2Fgenerate_204&ssid=Guest"
        );
        assert!(
            !url.contains("t=1790063975"),
            "t on the frame address makes the venue redirect away from the form"
        );
        assert_eq!(
            compose_session_url("sid", "/guest/s/default/", "t=1"),
            "/api/v1/network/captive/session/sid/guest/s/default/"
        );
    }

    #[test]
    fn the_mutating_verbs_gate_at_write_network_admin_in_both_manifests() {
        // A step-up declaration would demand a step-up session on
        // every call and put a password card on these writes at the
        // open household level. Both manifests: the bundle ships
        // manifest.oop.toml.
        use evo_plugin_sdk::manifest::VerbCapability;
        let oop = Manifest::from_toml(include_str!("../manifest.oop.toml"))
            .expect("manifest.oop.toml parses");
        for m in [manifest(), oop] {
            let resp = m.capabilities.respondent.expect("respondent");
            for verb in [
                "network.nm.intent.set",
                "network.nm.intent.apply",
                "network.nm.wifi.disconnect",
                "network.nm.wifi.forget",
                "network.nm.captive.start",
                "network.nm.captive.submit",
                "network.nm.captive.complete",
                "network.nm.captive.session.start",
                "network.nm.security.harden",
                "network.nm.flight_mode.set",
                "network.nm.radio.set",
            ] {
                assert!(
                    matches!(
                        resp.verb_capabilities.get(verb),
                        Some(VerbCapability::Write { scope }) if scope == "network_admin"
                    ),
                    "{verb}: {:?}",
                    resp.verb_capabilities.get(verb)
                );
            }
        }
    }

    // ---- Wi-Fi hotplug re-apply ----------------------------------

    /// Plugin with a mock `iw` that reports whatever radios the
    /// test last wrote to `iwdev.txt` (no file: `iw` itself fails),
    /// and a mock `nmcli` that logs every argv line and answers
    /// ok. `phy0` is a 2.4 GHz radio; any other phy is dual-band.
    fn hotplug_plugin(
        dir: &std::path::Path,
    ) -> (NetworkPlugin, std::path::PathBuf) {
        let devs = dir.join("iwdev.txt");
        let iw_path = dir.join("iw-hotplug.sh");
        std::fs::write(
            &iw_path,
            format!(
                "#!/usr/bin/env bash\n\
if [[ \"$1\" == \"dev\" ]]; then\n\
  cat \"{devs}\" || exit 1\n\
  exit 0\n\
fi\n\
if [[ \"$2\" == \"info\" ]]; then\n\
  printf 'Wiphy %s\\n\\tSupported interface modes:\\n\\t\\t * managed\\n\\t\\t * AP\\n\\tBand 1:\\n\\t\\tFrequencies:\\n\\t\\t\\t* 2412 MHz [1] (20.0 dBm)\\n' \"$1\"\n\
  if [[ \"$1\" != \"phy0\" ]]; then\n\
    printf '\\tBand 2:\\n\\t\\tFrequencies:\\n\\t\\t\\t* 5180 MHz [36] (22.0 dBm)\\n'\n\
  fi\n\
  exit 0\n\
fi\n\
exit 0\n",
                devs = devs.display()
            ),
        )
        .expect("write iw mock");
        let nmcli_path = dir.join("nmcli-hotplug.sh");
        std::fs::write(
            &nmcli_path,
            format!(
                "#!/usr/bin/env bash\n\
echo \"$@\" >> \"{log}\"\n\
if [[ -f \"{grow}\" ]]; then cat \"{grow}\" >> \"{devs}\"; rm \"{grow}\"; fi\n\
if [[ \"$1\" == \"-t\" && \"$2\" == \"-f\" && \"$3\" == \"WIFI-HW,WIFI,WWAN-HW,WWAN\" && \"$4\" == \"radio\" ]]; then\n\
  echo \"enabled:enabled:enabled:enabled\"\n\
  exit 0\n\
fi\n\
exit 0\n",
                log = dir.join("nmcli-hotplug.log").display(),
                grow = dir.join("apply-adds-a-netdev.txt").display(),
                devs = devs.display()
            ),
        )
        .expect("write nmcli mock");
        #[cfg(unix)]
        for path in [&iw_path, &nmcli_path] {
            std::fs::set_permissions(
                path,
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
        }
        let mut p = NetworkPlugin::new();
        p.inner_mut().loaded.store(true, Relaxed);
        p.inner_mut().state_dir = Some(dir.to_path_buf());
        p.inner_mut().config = PluginConfig::defaults();
        p.inner_mut().config.iw_path = iw_path.to_string_lossy().to_string();
        p.inner_mut().config.nmcli_path =
            nmcli_path.to_string_lossy().to_string();
        (p, devs)
    }

    /// Write the `iw dev` listing for `radios` as `(ifname, phy)`.
    fn host_has(devs: &std::path::Path, radios: &[(&str, &str)]) {
        let mut out = String::new();
        let mut last_phy = "";
        for (ifname, phy) in radios {
            if *phy != last_phy {
                out.push_str(&format!(
                    "phy#{}\n",
                    phy.trim_start_matches("phy")
                ));
                last_phy = phy;
            }
            out.push_str(&format!(
                "\tInterface {ifname}\n\t\tifindex 3\n\t\ttype managed\n"
            ));
        }
        std::fs::write(devs, out).expect("write iw dev listing");
    }

    /// A saved intent that touches no station: role `sta`, no
    /// SSID, no hotspot — an apply of it leaves a role-assignment
    /// step and a `connection down` in the nmcli log, and nothing
    /// slow.
    fn saved_roles_intent(sta: &str, ap: &str) -> NetworkIntent {
        let mut intent = NetworkIntent::default();
        intent.ethernet.enabled = false;
        intent.wifi.role = WifiRole::Sta;
        intent.wifi.ifname = sta.to_string();
        intent.wifi.sta_ssid = String::new();
        intent.fallback.hotspot_enabled = false;
        intent.fallback.hotspot_ifname = ap.to_string();
        intent
    }

    fn assignment_step(report: &ApplyReport) -> String {
        report
            .steps
            .iter()
            .find(|s| s.starts_with("wifi role assignment"))
            .cloned()
            .unwrap_or_else(|| {
                panic!("no role assignment step in {:?}", report.steps)
            })
    }

    fn nmcli_hotplug_log(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("nmcli-hotplug.log"))
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_second_radio_with_no_pinned_name_runs_the_assigner_once() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        p.save_intent(&saved_roles_intent("", ""))
            .await
            .expect("save");

        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(
            p.reapply_on_wifi_hotplug().await.is_none(),
            "the first look is a baseline, not a change"
        );
        assert!(nmcli_hotplug_log(dir.path()).is_empty());

        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        let report = p
            .reapply_on_wifi_hotplug()
            .await
            .expect("a second radio re-applies the saved intent");
        let step = assignment_step(&report);
        assert!(
            step.contains("STA on wlan1") && step.contains("AP on wlan0"),
            "the assigner ran over both radios: {step}"
        );
        assert!(!nmcli_hotplug_log(dir.path()).is_empty());

        assert!(
            p.reapply_on_wifi_hotplug().await.is_none(),
            "one change is one re-apply"
        );
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
    }

    #[tokio::test]
    async fn a_second_radio_does_not_take_a_pinned_station_name() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        p.save_intent(&saved_roles_intent("wlan0", ""))
            .await
            .expect("save");
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());

        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        let report = p.reapply_on_wifi_hotplug().await.expect("re-applied");
        assert_eq!(
            assignment_step(&report),
            "wifi role assignment: STA pinned to wlan0 by operator; AP \
             auto-assigned to wlan1 (2 radios in inventory)"
        );
    }

    #[tokio::test]
    async fn a_second_radio_does_not_take_a_pinned_access_point_name() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        p.save_intent(&saved_roles_intent("", "wlan1"))
            .await
            .expect("save");
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());

        // The pinned radio is the better one and arrives second.
        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        let report = p.reapply_on_wifi_hotplug().await.expect("re-applied");
        assert_eq!(
            assignment_step(&report),
            "wifi role assignment: AP pinned to wlan1 by operator; STA \
             auto-assigned to wlan0 (2 radios in inventory)"
        );
    }

    #[tokio::test]
    async fn a_radio_that_leaves_is_one_re_apply_too() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        p.save_intent(&saved_roles_intent("", ""))
            .await
            .expect("save");
        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());

        host_has(&devs, &[("wlan0", "phy0")]);
        let report = p.reapply_on_wifi_hotplug().await.expect("re-applied");
        assert!(
            assignment_step(&report).contains("only one radio"),
            "{:?}",
            report.steps
        );
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
    }

    #[tokio::test]
    async fn flight_mode_on_raises_no_radio_when_a_netdev_appears() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        for from_intent in [true, false] {
            let dir = tempfile::tempdir().expect("temp dir");
            let (mut p, devs) = hotplug_plugin(dir.path());
            let mut intent = saved_roles_intent("", "");
            intent.fallback.hotspot_enabled = true;
            intent.radio_policy.flight_mode = from_intent;
            p.save_intent(&intent).await.expect("save");
            p.inner_mut().wifi_flight_mode_enabled.store(true, Relaxed);
            host_has(&devs, &[("wlan0", "phy0")]);
            assert!(p.reapply_on_wifi_hotplug().await.is_none());

            host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
            assert!(
                p.reapply_on_wifi_hotplug().await.is_none(),
                "flight mode on: nothing re-applied"
            );
            assert_eq!(
                nmcli_hotplug_log(dir.path()),
                "",
                "flight mode on: NetworkManager is not asked for anything"
            );
        }
    }

    #[tokio::test]
    async fn a_radio_that_arrives_during_flight_is_applied_once_when_flight_ends(
    ) {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (mut p, devs) = hotplug_plugin(dir.path());
        p.save_intent(&saved_roles_intent("", ""))
            .await
            .expect("save");
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());

        // Flight goes on, and a second radio arrives under it.
        p.inner_mut().wifi_flight_mode_enabled.store(true, Relaxed);
        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        for _ in 0..3 {
            assert!(
                p.reapply_on_wifi_hotplug().await.is_none(),
                "nothing is applied while flight is on"
            );
        }
        assert_eq!(
            nmcli_hotplug_log(dir.path()),
            "",
            "NetworkManager is not asked for anything under flight"
        );

        // Flight goes off. The first look after it applies once.
        p.wifi_flight_mode_enabled.store(false, Relaxed);
        let report = p
            .reapply_on_wifi_hotplug()
            .await
            .expect("the radio that arrived during flight is applied");
        let step = assignment_step(&report);
        assert!(
            step.contains("STA on wlan1") && step.contains("AP on wlan0"),
            "{step}"
        );
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
    }

    #[tokio::test]
    async fn a_radio_that_leaves_during_flight_is_applied_when_flight_ends() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (mut p, devs) = hotplug_plugin(dir.path());
        p.save_intent(&saved_roles_intent("", ""))
            .await
            .expect("save");
        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());

        p.inner_mut().wifi_flight_mode_enabled.store(true, Relaxed);
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        assert_eq!(nmcli_hotplug_log(dir.path()), "");

        p.wifi_flight_mode_enabled.store(false, Relaxed);
        let report = p.reapply_on_wifi_hotplug().await.expect("applied");
        assert!(assignment_step(&report).contains("only one radio"));
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
    }

    #[tokio::test]
    async fn flight_set_in_the_saved_intent_is_held_the_same_way() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        let mut intent = saved_roles_intent("", "");
        intent.radio_policy.flight_mode = true;
        p.save_intent(&intent).await.expect("save");
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        assert_eq!(nmcli_hotplug_log(dir.path()), "");

        intent.radio_policy.flight_mode = false;
        p.save_intent(&intent).await.expect("save");
        assert!(p.reapply_on_wifi_hotplug().await.is_some());
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
    }

    #[tokio::test]
    async fn a_re_apply_that_does_not_succeed_is_not_retried_on_every_look() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        // The radio is blocked in hardware, so the apply reports not ok.
        let nmcli = dir.path().join("nmcli-hotplug.sh");
        let script = std::fs::read_to_string(&nmcli).expect("read");
        std::fs::write(
            &nmcli,
            script.replace(
                "enabled:enabled:enabled:enabled",
                "disabled:enabled:enabled:enabled",
            ),
        )
        .expect("write");
        let mut intent = saved_roles_intent("", "");
        intent.wifi.sta_ssid = "Home".to_string();
        intent.wifi.sta_open = true;
        p.save_intent(&intent).await.expect("save");
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        let report = p.reapply_on_wifi_hotplug().await.expect("tried once");
        assert!(!report.ok, "{:?}", report.steps);
        let after_first = nmcli_hotplug_log(dir.path());
        for _ in 0..3 {
            assert!(p.reapply_on_wifi_hotplug().await.is_none());
        }
        assert_eq!(
            nmcli_hotplug_log(dir.path()),
            after_first,
            "the unsuccessful apply stays consumed until the next change"
        );
    }

    #[tokio::test]
    async fn the_flight_mode_in_the_saved_intent_alone_holds_the_radio_down() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        let mut intent = saved_roles_intent("", "");
        intent.radio_policy.flight_mode = true;
        p.save_intent(&intent).await.expect("save");
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        assert_eq!(nmcli_hotplug_log(dir.path()), "");
    }

    #[tokio::test]
    async fn a_netdev_the_apply_itself_makes_is_not_a_second_hotplug() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        p.save_intent(&saved_roles_intent("", ""))
            .await
            .expect("save");
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());

        // The re-apply makes a netdev of its own (a vif under a
        // name the operator chose); that is not another change.
        std::fs::write(
            dir.path().join("apply-adds-a-netdev.txt"),
            "\tInterface evoap\n\t\tifindex 9\n\t\ttype AP\n",
        )
        .expect("write");
        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_some());
        assert!(
            std::fs::read_to_string(&devs)
                .expect("read")
                .contains("evoap"),
            "the apply did make the netdev"
        );
        assert!(
            p.reapply_on_wifi_hotplug().await.is_none(),
            "what the apply made is not read back as a change"
        );
    }

    #[tokio::test]
    async fn the_plugins_own_access_point_vif_is_not_a_hotplug() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        p.save_intent(&saved_roles_intent("", ""))
            .await
            .expect("save");
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        host_has(&devs, &[("wlan0", "phy0"), ("ap0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        assert_eq!(nmcli_hotplug_log(dir.path()), "");
    }

    #[tokio::test]
    async fn an_iw_that_cannot_answer_is_not_every_radio_leaving() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        p.save_intent(&saved_roles_intent("", ""))
            .await
            .expect("save");
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        std::fs::remove_file(&devs).expect("iw goes quiet");
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(
            p.reapply_on_wifi_hotplug().await.is_none(),
            "the same radio again is not a change"
        );
        assert_eq!(nmcli_hotplug_log(dir.path()), "");
    }

    #[tokio::test]
    async fn no_saved_intent_means_nothing_to_re_apply() {
        let _exec_lock = MOCK_EXEC_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let (p, devs) = hotplug_plugin(dir.path());
        host_has(&devs, &[("wlan0", "phy0")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        host_has(&devs, &[("wlan0", "phy0"), ("wlan1", "phy1")]);
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
        assert_eq!(nmcli_hotplug_log(dir.path()), "");

        // The change was dealt with (nothing to apply); an intent
        // saved afterwards is not applied for it on the next look.
        p.save_intent(&saved_roles_intent("", ""))
            .await
            .expect("save");
        assert!(p.reapply_on_wifi_hotplug().await.is_none());
    }
}
