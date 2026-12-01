// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! Tests for the system.backup plugin, against a stub that stands
//! in for the six owners: audio.delivery, audio.zones,
//! audio.playlist, audio.options, audio.favourites and audio.alarm
//! (audio.zones also answers the scene verbs) and system.locale.

use std::sync::Mutex;

use evo_plugin_sdk::contract::ShelfDispatchError;
use serde_json::json;

use super::*;

/// What the four owners hold.
#[derive(Clone)]
struct Owners {
    /// The `hw:N,M` outputs this device has.
    hardware: Vec<String>,
    /// The mixer controls each card has, by card index.
    mixers: Vec<(u32, Vec<String>)>,
    logical_outputs: Vec<Value>,
    zones: Vec<Value>,
    next_logical: u32,
    next_zone: u32,
    /// `(name, text)`, in list order.
    playlists: Vec<(String, String)>,
    record: Value,
    presets: Vec<Value>,
    /// The alarm, as `alarm.get` answers it.
    alarm: Option<Value>,
    /// The scenes, as `scene.get` answers them, in first-saved order.
    scenes: Vec<Value>,
    /// The operator's language, and the tags `language.set` applies.
    language: String,
    catalogues: Vec<String>,
    /// The zone in force, and the zones the host holds.
    timezone: String,
    host_zones: Vec<String>,
    /// Whether `timezone.set`, dispatched by the backup, is refused for
    /// want of `system_admin`, as the framework's dispatcher does.
    zone_gated: bool,
}

fn flat() -> Value {
    json!({ "freq_hz": 1000, "gain_db": 0.0, "q": 1.0 })
}

impl Owners {
    fn empty() -> Self {
        Self {
            hardware: vec!["hw:0,0".into(), "hw:1,0".into()],
            mixers: vec![
                (0, vec!["Master".into()]),
                (1, vec!["PCM".into(), "Digital".into()]),
            ],
            logical_outputs: Vec::new(),
            zones: Vec::new(),
            next_logical: 1,
            next_zone: 1,
            playlists: Vec::new(),
            record: json!({
                "v": 1,
                "resampling": { "enabled": false },
                "mixer_type": "software",
                "mixer_device": "",
                "mixer_control": "",
                "dop": false,
                "output_device": "",
                "volume_normalization": "disabled",
                "startup_volume_percent": 30,
                "max_volume_percent": 100,
                "volume_curve": "linear",
                "exclusive_mode": false,
                "crossfade_seconds": 0,
                "gapless": true,
                "composition_mode": "passthrough",
                "eq_engaged": false,
                "eq_bands": (0..10).map(|_| flat()).collect::<Vec<_>>(),
                "eq_presets": [],
            }),
            presets: Vec::new(),
            alarm: None,
            scenes: Vec::new(),
            language: "en".into(),
            catalogues: vec!["en".into()],
            timezone: "Europe/London".into(),
            host_zones: vec![
                "Europe/London".into(),
                "Asia/Kolkata".into(),
                "Etc/UTC".into(),
            ],
            zone_gated: true,
        }
    }

    /// A device someone has set up.
    fn set_up() -> Self {
        let mut o = Self::empty();
        o.logical_outputs = vec![
            json!({ "id": "logical:3", "name": "Kitchen", "output_id": "hw:0,0" }),
            json!({ "id": "logical:5", "name": "Porch", "output_id": "hw:1,0" }),
        ];
        o.next_logical = 6;
        let mut bands: Vec<Value> = (0..10).map(|_| flat()).collect();
        bands[2] = json!({ "freq_hz": 250, "gain_db": -3.5, "q": 0.7 });
        o.zones = vec![json!({
            "id": "zone:2",
            "name": "Downstairs",
            "logical_output_ids": ["logical:5", "logical:3"],
            "eq": { "engaged": true, "bands": bands },
        })];
        o.next_zone = 3;
        o.playlists = vec![
            (
                "Morning".into(),
                "#EXTM3U\n#PLAYLIST:Morning\nINTERNAL/a.flac\n".into(),
            ),
            (
                "Late".into(),
                "#EXTM3U\n#PLAYLIST:Late\nNAS/x/b.flac\n".into(),
            ),
            (
                "Quiet".into(),
                "#EXTM3U\n#PLAYLIST:Quiet\n".into(),
            ),
            (
                "__favourites__".into(),
                "#EXTM3U\n#PLAYLIST:__favourites__\nINTERNAL/a.flac\nNAS/x/b.flac\n"
                    .into(),
            ),
        ];
        o.scenes = vec![
            json!({ "name": "Evening", "zones": o.zones.clone() }),
            json!({ "name": "Quiet", "zones": [] }),
        ];
        o.alarm = Some(json!({
            "weekdays": ["mon", "fri"],
            "time": "06:30",
            "playlist_name": "Morning",
        }));
        o.record["mixer_type"] = json!("hardware");
        o.record["mixer_device"] = json!("hw:1");
        o.record["mixer_control"] = json!("PCM");
        o.record["output_device"] = json!("hw:1,0");
        o.record["volume_normalization"] = json!("album");
        o.record["startup_volume_percent"] = json!(60);
        o.record["max_volume_percent"] = json!(80);
        o.record["crossfade_seconds"] = json!(4);
        o.record["composition_mode"] = json!("eq_only");
        o.record["eq_engaged"] = json!(true);
        o.record["eq_bands"][0] =
            json!({ "freq_hz": 60, "gain_db": 2.0, "q": 1.2 });
        o.presets = vec![json!({
            "name": "Warm",
            "bands": (0..10).map(|_| flat()).collect::<Vec<_>>(),
        })];
        o.record["eq_presets"] = json!(o.presets);
        o
    }
}

/// Stands in for the four owners: answers their verbs over the
/// state above, refuses as they refuse, and records every call.
struct Stub {
    owners: Mutex<Owners>,
    calls: Mutex<Vec<(String, String, Value)>>,
    /// A verb that fails as if its owner could not answer.
    broken: Option<&'static str>,
}

impl Stub {
    fn new(owners: Owners) -> Arc<Self> {
        Arc::new(Self {
            owners: Mutex::new(owners),
            calls: Mutex::new(Vec::new()),
            broken: None,
        })
    }

    fn owners(&self) -> Owners {
        self.owners.lock().unwrap().clone()
    }

    fn calls(&self) -> Vec<(String, String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    fn verbs(&self) -> Vec<String> {
        self.calls().into_iter().map(|(_, v, _)| v).collect()
    }

    fn answer(&self, verb: &str, p: &Value) -> Result<Value, String> {
        if self.broken == Some(verb) {
            return Err("owner unavailable".into());
        }
        let mut o = self.owners.lock().unwrap();
        let s = |k: &str| p[k].as_str().unwrap_or_default().to_string();
        let ok = json!({ "v": 1, "status": "ok" });
        match verb {
            "delivery.list_logical_outputs" => {
                Ok(json!({ "v": 1, "logical_outputs": o.logical_outputs }))
            }
            "delivery.add_logical_output" => {
                let (name, output_id) = (s("name"), s("output_id"));
                if !o.hardware.contains(&output_id) {
                    return Err(format!("unknown output {output_id}"));
                }
                if o.logical_outputs.iter().any(|l| {
                    l["name"].as_str().unwrap().eq_ignore_ascii_case(&name)
                }) {
                    return Err(format!("name {name} is taken"));
                }
                let id = format!("logical:{}", o.next_logical);
                o.next_logical += 1;
                let row =
                    json!({ "id": id, "name": name, "output_id": output_id });
                o.logical_outputs.push(row.clone());
                Ok(json!({ "v": 1, "logical_output": row }))
            }
            "zone.list" => Ok(json!({ "v": 1, "zones": o.zones })),
            "zone.add" => {
                let name = s("name");
                if o.zones.iter().any(|z| {
                    z["name"].as_str().unwrap().eq_ignore_ascii_case(&name)
                }) {
                    return Err(format!("zone name {name} is taken"));
                }
                for id in p["logical_output_ids"].as_array().unwrap() {
                    if !o.logical_outputs.iter().any(|l| l["id"] == *id) {
                        return Err(format!("unknown logical output {id}"));
                    }
                }
                let id = format!("zone:{}", o.next_zone);
                o.next_zone += 1;
                let zone = json!({
                    "id": id,
                    "name": name,
                    "logical_output_ids": p["logical_output_ids"],
                    "eq": { "engaged": false, "bands": (0..10).map(|_| flat()).collect::<Vec<_>>() },
                });
                o.zones.push(zone.clone());
                Ok(json!({ "v": 1, "zone": zone }))
            }
            "zone.set_eq_band"
            | "zone.set_eq_engaged"
            | "zone.remove_eq_band" => {
                let id = p["id"].clone();
                let zone = o
                    .zones
                    .iter_mut()
                    .find(|z| z["id"] == id)
                    .ok_or("unknown zone")?;
                if verb == "zone.set_eq_engaged" {
                    zone["eq"]["engaged"] = p["engaged"].clone();
                } else if verb == "zone.remove_eq_band" {
                    let i = p["index"].as_u64().unwrap() as usize;
                    zone["eq"]["bands"].as_array_mut().unwrap().remove(i);
                } else {
                    let i = p["index"].as_u64().unwrap() as usize;
                    let band = json!({
                        "freq_hz": p["freq_hz"], "gain_db": p["gain_db"], "q": p["q"],
                    });
                    let bands = zone["eq"]["bands"].as_array_mut().unwrap();
                    if i == bands.len() {
                        bands.push(band);
                    } else {
                        bands[i] = band;
                    }
                }
                Ok(json!({ "v": 1, "zone": zone.clone() }))
            }
            "playlist.list_playlists" => Ok(json!({
                "v": 1,
                "playlists": o.playlists.iter().map(|(n, t)| json!({
                    "name": n, "item_count": t.lines().filter(|l| !l.starts_with('#')).count(),
                    "modified_at_ms": null,
                })).collect::<Vec<_>>(),
            })),
            "playlist.export_file" => {
                let name = s("name");
                let text = o
                    .playlists
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, t)| t.clone())
                    .ok_or("no such playlist")?;
                Ok(json!({
                    "v": 1, "name": name, "format": p["format"],
                    "filename": format!("{name}.m3u"), "entries": 1, "content": text,
                }))
            }
            "delivery.list_mixers" => {
                // As the delivery plugin: the card by index, short id or
                // name; a card it does not have answers no controls.
                let card = s("card");
                let controls: Vec<String> = o
                    .mixers
                    .iter()
                    .find(|(idx, _)| {
                        card == idx.to_string()
                            || card == format!("card{idx}")
                            || card == format!("Card{idx}")
                    })
                    .map(|(_, c)| c.clone())
                    .unwrap_or_default();
                Ok(json!({ "v": 1, "card": card, "controls": controls }))
            }
            "delivery.list_outputs" => {
                let rows: Vec<Value> = o
                    .hardware
                    .iter()
                    .map(|id| {
                        let (card, dev) = id
                            .trim_start_matches("hw:")
                            .split_once(',')
                            .unwrap();
                        json!({
                            "card_idx": card.parse::<u32>().unwrap(),
                            "device_idx": dev.parse::<u32>().unwrap(),
                            "card_name": format!("Card{card}"),
                            "card_id": format!("card{card}"),
                            "alsa_id": id,
                        })
                    })
                    .collect();
                Ok(json!({ "v": 1, "outputs": rows }))
            }
            "playlist.create_playlist" => {
                let name = s("name");
                if o.playlists.iter().any(|(n, _)| *n == name) {
                    return Err(format!("playlist {name} exists"));
                }
                o.playlists.push((
                    name.clone(),
                    format!("#EXTM3U\n#PLAYLIST:{name}\n"),
                ));
                Ok(ok)
            }
            "favourites.add_favourite" => {
                let uri = s("uri");
                if uri.starts_with("GONE/") {
                    return Err(format!("{uri} is not in the library"));
                }
                let at =
                    o.playlists.iter().position(|(n, _)| n == "__favourites__");
                let at = at.unwrap_or_else(|| {
                    o.playlists.push((
                        "__favourites__".into(),
                        "#EXTM3U\n#PLAYLIST:__favourites__\n".into(),
                    ));
                    o.playlists.len() - 1
                });
                if !o.playlists[at].1.lines().any(|l| l == uri) {
                    o.playlists[at].1.push_str(&format!("{uri}\n"));
                }
                Ok(ok)
            }
            "scene.list" => Ok(json!({
                "v": 1,
                "scenes": o.scenes.iter().map(|s| s["name"].clone()).collect::<Vec<_>>(),
            })),
            "scene.get" => {
                let name = s("name");
                let scene = o
                    .scenes
                    .iter()
                    .find(|sc| sc["name"] == json!(name))
                    .ok_or("unknown scene")?;
                Ok(json!({ "v": 1, "scene": scene }))
            }
            "scene.put" => {
                let scene = p["scene"].clone();
                let name =
                    scene["name"].as_str().unwrap_or_default().to_string();
                if p.get("overwrite") == Some(&json!(true)) {
                    return Err("the backup never overwrites a scene".into());
                }
                if o.scenes.iter().any(|sc| {
                    sc["name"].as_str().unwrap().eq_ignore_ascii_case(&name)
                }) {
                    return Err(format!("a scene named {name} already exists"));
                }
                for z in scene["zones"].as_array().unwrap() {
                    for id in z["logical_output_ids"].as_array().unwrap() {
                        if !o.logical_outputs.iter().any(|l| l["id"] == *id) {
                            return Err(format!("unknown logical output {id}"));
                        }
                    }
                }
                o.scenes.push(scene.clone());
                Ok(json!({ "v": 1, "scene": scene }))
            }
            "language.get" => Ok(json!({ "v": 1, "language": o.language })),
            "language.set" => {
                let asked = s("language");
                if let Some(tag) = o
                    .catalogues
                    .iter()
                    .find(|c| c.eq_ignore_ascii_case(asked.trim()))
                    .cloned()
                {
                    o.language = tag;
                }
                Ok(json!({ "v": 1, "language": o.language }))
            }
            "timezone.get" => Ok(json!({ "v": 1, "timezone": o.timezone })),
            "timezone.set" => {
                if o.zone_gated {
                    return Err(
                        "verb_capability_scope_not_granted: timezone.set needs write:system_admin"
                            .into(),
                    );
                }
                let asked = s("timezone");
                if o.host_zones.contains(&asked) {
                    o.timezone = asked;
                }
                Ok(json!({ "v": 1, "timezone": o.timezone }))
            }
            "alarm.get" => Ok(json!({ "v": 1, "alarm": o.alarm })),
            "alarm.set" => {
                o.alarm = Some(json!({
                    "weekdays": p["weekdays"], "time": p["time"],
                    "playlist_name": p["playlist_name"],
                }));
                Ok(json!({ "v": 1, "alarm": o.alarm }))
            }
            "playlist.import_file" => {
                let (name, text) = (s("name"), s("content"));
                if name == "__favourites__" {
                    return Err(
                        "the system-managed favourites playlist; use the favourites shelf"
                            .into(),
                    );
                }
                if !text.lines().any(|l| !l.is_empty() && !l.starts_with('#')) {
                    return Err(
                        "nothing to import: the file holds no rows".into()
                    );
                }
                if o.playlists.iter().any(|(n, _)| *n == name)
                    && p["overwrite"] != json!(true)
                {
                    return Err(format!("playlist {name} exists"));
                }
                // A row this device has no file for is skipped.
                let skipped: Vec<Value> = text
                    .lines()
                    .filter(|l| l.starts_with("GONE/"))
                    .map(|l| json!({ "entry": l, "reason": "not in the library" }))
                    .collect();
                o.playlists.push((name.clone(), text));
                Ok(json!({
                    "v": 1,
                    "status": if skipped.is_empty() { "ok" } else { "partial" },
                    "name": name, "skipped": skipped,
                }))
            }
            "options.get_settings" => Ok(o.record.clone()),
            "options.list_eq_presets" => {
                Ok(json!({ "v": 1, "presets": o.presets }))
            }
            "options.save_eq_preset" => {
                let name = p["name"].clone();
                o.presets.retain(|q| q["name"] != name);
                o.presets.push(json!({ "name": name, "bands": p["bands"] }));
                Ok(ok)
            }
            "options.set_eq_band" => {
                let i = p["index"].as_u64().unwrap() as usize;
                o.record["eq_bands"][i] = json!({
                    "freq_hz": p["freq_hz"], "gain_db": p["gain_db"], "q": p["q"],
                });
                Ok(ok)
            }
            "options.set_eq_engaged" => {
                o.record["eq_engaged"] = p["value"].clone();
                Ok(ok)
            }
            v if v.starts_with("options.set_") => {
                let (field, key) = SETTERS
                    .iter()
                    .find(|(_, verb, _)| *verb == v)
                    .map(|(f, _, k)| (*f, *k))
                    .ok_or_else(|| {
                        format!("{v} is not a setter this stub knows")
                    })?;
                // As the real owner: `output_device` is taken whatever it
                // names.
                let value = p[key].clone();
                if field == "startup_volume_percent"
                    && value.as_u64() > o.record["max_volume_percent"].as_u64()
                {
                    return Err("startup above max".into());
                }
                o.record[field] = value;
                Ok(ok)
            }
            other => Err(format!("{other} is not a verb the backup may call")),
        }
    }
}

impl ShelfRequestDispatcher for Stub {
    fn dispatch<'a>(
        &'a self,
        shelf: &'a str,
        request_type: &'a str,
        payload: Vec<u8>,
        _instance_id: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<Vec<u8>, ShelfDispatchError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let p: Value =
                serde_json::from_slice(&payload).unwrap_or(Value::Null);
            self.calls.lock().unwrap().push((
                shelf.to_string(),
                request_type.to_string(),
                p.clone(),
            ));
            self.answer(request_type, &p)
                .map(|a| a.to_string().into_bytes())
                .map_err(|detail| ShelfDispatchError::Permanent { detail })
        })
    }
}

fn plugin_on(stub: &Arc<Stub>) -> BackupPlugin {
    let mut p = BackupPlugin::new();
    p.dispatcher = Some(Arc::clone(stub) as Arc<dyn ShelfRequestDispatcher>);
    p.loaded = true;
    p
}

fn req(verb: &str, payload: Value) -> Request {
    Request {
        request_type: verb.to_string(),
        payload: payload.to_string().into_bytes(),
        correlation_id: 1,
        deadline: None,
        instance_id: None,
        principal_scope: None,
        has_step_up: true,
    }
}

async fn export_from(owners: Owners) -> (Value, Arc<Stub>) {
    let stub = Stub::new(owners);
    let resp = plugin_on(&stub)
        .handle_request(&req(VERB_EXPORT, json!({ "v": 1 })))
        .await
        .unwrap();
    let answer: Value = serde_json::from_slice(&resp.payload).unwrap();
    (answer["backup"].clone(), stub)
}

async fn import_into(
    stub: &Arc<Stub>,
    backup: Value,
) -> Result<Vec<Value>, PluginError> {
    let resp = plugin_on(stub)
        .handle_request(&req(VERB_IMPORT, json!({ "v": 1, "backup": backup })))
        .await?;
    let answer: Value = serde_json::from_slice(&resp.payload).unwrap();
    assert_eq!(answer["v"], 1);
    Ok(answer["refused"].as_array().unwrap().clone())
}

/// The verbs a backup may call; anything else is a fault.
const READS: &[&str] = &[
    "delivery.list_logical_outputs",
    "zone.list",
    "playlist.list_playlists",
    "playlist.export_file",
    "options.get_settings",
    "options.list_eq_presets",
    "alarm.get",
    "scene.list",
    "scene.get",
    "language.get",
    "timezone.get",
];

// ----- manifest / surface -----

#[test]
fn both_manifests_stock_system_backup_with_two_system_admin_writes() {
    let oop = Manifest::from_toml(include_str!("../manifest.oop.toml"))
        .expect("manifest.oop.toml parses");
    for m in [manifest(), oop] {
        assert_eq!(m.plugin.name, PLUGIN_NAME);
        assert_eq!(m.target.shelf, "system.backup");
        assert_eq!(m.target.shape, 1);
        let resp = m.capabilities.respondent.expect("respondent");
        assert_eq!(resp.request_types, vec![VERB_EXPORT, VERB_IMPORT]);
        for verb in [VERB_EXPORT, VERB_IMPORT] {
            match resp.verb_capabilities.get(verb) {
                Some(evo_plugin_sdk::manifest::VerbCapability::Write {
                    scope,
                }) => {
                    assert_eq!(scope, "system_admin")
                }
                other => {
                    panic!("{verb} must be write/system_admin, got {other:?}")
                }
            }
        }
    }
}

#[tokio::test]
async fn describe_names_the_manifest_verbs() {
    let d = BackupPlugin::new().describe().await;
    let declared = manifest().capabilities.respondent.unwrap().request_types;
    assert_eq!(d.runtime_capabilities.request_types, declared);
}

// ----- export_backup -----

/// The backup is the owners' own answers, read and nothing else.
#[tokio::test]
async fn export_answers_the_three_domains_from_their_owners() {
    let owners = Owners::set_up();
    let (backup, stub) = export_from(owners.clone()).await;
    assert_eq!(backup["v"], 1);
    assert_eq!(
        backup["config"]["logical_outputs"],
        json!(owners.logical_outputs)
    );
    assert_eq!(backup["config"]["zones"], json!(owners.zones));
    assert_eq!(
        backup["playlists"],
        json!(owners
            .playlists
            .iter()
            .map(|(n, t)| json!({ "name": n, "m3u": t }))
            .collect::<Vec<_>>())
    );
    assert_eq!(backup["settings"]["record"], owners.record);
    assert_eq!(backup["settings"]["eq_presets"], json!(owners.presets));
    for (shelf, verb, payload) in stub.calls() {
        assert!(READS.contains(&verb.as_str()), "export called {verb}");
        assert!([
            "audio.delivery",
            "audio.zones",
            "audio.playlist",
            "audio.options",
            "audio.alarm",
            "system.locale"
        ]
        .contains(&shelf.as_str()));
        if verb == "playlist.export_file" {
            assert_eq!(payload["format"], "m3u");
            assert_eq!(payload["absolute"], false, "library-relative rows");
        }
    }
}

/// If an owner cannot answer, there is no backup with that domain
/// left out: the export is refused.
#[tokio::test]
async fn an_owner_that_cannot_answer_refuses_the_export() {
    for verb in READS {
        let stub = Arc::new(Stub {
            owners: Mutex::new(Owners::set_up()),
            calls: Mutex::new(Vec::new()),
            broken: Some(verb),
        });
        let r = plugin_on(&stub)
            .handle_request(&req(VERB_EXPORT, json!({ "v": 1 })))
            .await;
        assert!(matches!(r, Err(PluginError::Transient(_))), "{verb}: {r:?}");
    }
}

// ----- import_backup -----

/// A zone whose EQ was grown past ten bands, or cut below ten, goes
/// back with the band count it had, each band in its place.
#[tokio::test]
async fn a_zone_eq_goes_back_at_the_band_count_it_had() {
    for count in [31usize, 20, 10, 6, 1] {
        let mut owners = Owners::set_up();
        let bands: Vec<Value> = (0..count)
            .map(|i| json!({ "freq_hz": 100 + i as u32, "gain_db": (i as f64) / 10.0, "q": 1.25 }))
            .collect();
        owners.zones[0]["eq"]["bands"] = json!(bands);
        let (backup, _) = export_from(owners).await;
        let stub = Stub::new(Owners::empty());
        let refused = import_into(&stub, backup).await.unwrap();
        assert!(refused.is_empty(), "{count}: {refused:?}");
        let after = stub.owners();
        let got = after.zones[0]["eq"]["bands"].as_array().unwrap();
        assert_eq!(got.len(), count, "{count} bands in, {} out", got.len());
        for (i, b) in got.iter().enumerate() {
            assert_eq!(b["freq_hz"], 100 + i as u32, "{count}: band {i}");
            assert_eq!(b["gain_db"], (i as f64) / 10.0, "{count}: band {i}");
        }
    }
}

/// A backup taken on one device goes back onto an empty one:
/// config, then settings, then playlists, zone membership mapped
/// to the ids the device mints, and composition_mode not sent.
#[tokio::test]
async fn a_backup_goes_back_onto_an_empty_device() {
    let (backup, _) = export_from(Owners::set_up()).await;
    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");

    let after = stub.owners();
    let lo = |name: &str| {
        after
            .logical_outputs
            .iter()
            .find(|l| l["name"] == name)
            .unwrap()["id"]
            .clone()
    };
    assert_eq!(after.zones.len(), 1);
    let zone = &after.zones[0];
    assert_eq!(zone["name"], "Downstairs");
    assert_eq!(
        zone["logical_output_ids"],
        json!([lo("Porch"), lo("Kitchen")])
    );
    assert_ne!(lo("Kitchen"), "logical:3", "ids are minted, not copied");
    assert_eq!(zone["eq"]["engaged"], true);
    assert_eq!(
        zone["eq"]["bands"][2],
        json!({ "freq_hz": 250, "gain_db": -3.5, "q": 0.7 })
    );

    let set_up = Owners::set_up();
    for field in [
        "mixer_type",
        "mixer_device",
        "output_device",
        "volume_normalization",
        "startup_volume_percent",
        "max_volume_percent",
        "crossfade_seconds",
        "eq_engaged",
        "eq_bands",
    ] {
        assert_eq!(after.record[field], set_up.record[field], "{field}");
    }
    assert_eq!(
        after.record["composition_mode"], "passthrough",
        "not written"
    );
    assert_eq!(after.presets, set_up.presets);
    assert_eq!(after.playlists, set_up.playlists);
    assert_eq!(after.alarm, set_up.alarm, "the alarm went back");
    assert_eq!(after.scenes.len(), 2, "both scenes went back");
    assert_eq!(
        after.scenes[1], set_up.scenes[1],
        "the empty scene as it was"
    );
    assert_eq!(
        after.scenes[0]["zones"][0]["logical_output_ids"],
        json!([lo("Porch"), lo("Kitchen")]),
        "the scene's outputs are the ids the device minted, not the old ones"
    );
    assert_eq!(
        after.scenes[0]["zones"][0]["id"], "zone:2",
        "its zone id as it was"
    );
    assert_eq!(
        after.scenes[0]["zones"][0]["eq"], set_up.scenes[0]["zones"][0]["eq"],
        "its EQ as it was"
    );

    let verbs = stub.verbs();
    let first = |v: &str| verbs.iter().position(|x| x == v).unwrap();
    let last =
        |pfx: &str| verbs.iter().rposition(|x| x.starts_with(pfx)).unwrap();
    assert!(
        last("zone.") < first("options.set_resampling"),
        "config before settings"
    );
    assert!(
        last("options.") < first("playlist.import_file"),
        "settings before playlists"
    );
    assert!(
        last("zone.") < first("scene.put"),
        "the scenes go back after the zones they snapshot"
    );
    assert!(
        last("scene.") < first("options.set_resampling"),
        "scenes are config, before settings"
    );
    assert!(
        last("options.") < first("language.get"),
        "the locale goes back after the settings"
    );
    assert!(
        last("language.") < first("playlist.create_playlist"),
        "and before the playlists"
    );
    assert!(
        last("playlist.") < first("alarm.set"),
        "the alarm goes back after the playlists it names"
    );
    assert!(
        first("options.set_mixer_device") < first("options.set_mixer_type")
    );
    assert!(
        first("options.set_max_volume") < first("options.set_startup_volume")
    );
    assert!(!verbs.iter().any(|v| v == "options.set_composition_mode"));
}

/// A device that lacks hardware the backup names refuses those
/// items; they are reported, nothing is put in their place, and
/// everything else still goes back.
#[tokio::test]
async fn a_missing_device_is_a_refusal_not_a_guess() {
    let (backup, _) = export_from(Owners::set_up()).await;
    let mut lacking = Owners::empty();
    lacking.hardware = vec!["hw:0,0".into()];
    let stub = Stub::new(lacking);
    let refused = import_into(&stub, backup).await.unwrap();
    let items: Vec<&str> = refused
        .iter()
        .map(|r| r["item"].as_str().unwrap())
        .collect();
    assert_eq!(
        items,
        [
            "logical output Porch",
            "zone Downstairs",
            "scene Evening",
            "output_device"
        ],
        "{refused:?}"
    );
    assert_eq!(
        refused[1]["reason"],
        "its logical output logical:5 did not go back"
    );
    assert_eq!(
        refused[2]["reason"], "its logical output logical:5 did not go back",
        "a scene that names it is not put"
    );
    let after = stub.owners();
    assert_eq!(after.logical_outputs.len(), 1, "Kitchen went back");
    assert_eq!(
        after
            .scenes
            .iter()
            .map(|s| s["name"].clone())
            .collect::<Vec<_>>(),
        [json!("Quiet")],
        "the scene with no zones went back; the one that names Porch did not"
    );
    assert!(after.zones.is_empty(), "no zone with a shrunken membership");
    assert_eq!(after.record["output_device"], "", "not replaced by a guess");
    assert_eq!(after.record["mixer_type"], "hardware", "the rest went back");
    assert_eq!(after.playlists.len(), 4, "every playlist went back");
}

/// Pin: import removes nothing the device already has. A name it
/// already holds is refused and reported; what it holds is left as
/// it was; no verb that removes, deletes, clears or resets is sent;
/// and every playlist import says overwrite false.
#[tokio::test]
async fn import_removes_nothing_the_device_has() {
    let (backup, _) = export_from(Owners::set_up()).await;
    let mut holding = Owners::set_up();
    holding.playlists[0].1 =
        "#EXTM3U\n#PLAYLIST:Morning\nINTERNAL/mine.flac\n".into();
    let before = holding.clone();
    let stub = Stub::new(holding);
    let refused = import_into(&stub, backup).await.unwrap();
    let items: Vec<&str> = refused
        .iter()
        .map(|r| r["item"].as_str().unwrap())
        .collect();
    for held in [
        "logical output Kitchen",
        "logical output Porch",
        "zone Downstairs",
        "playlist Morning",
        "playlist Late",
        "scene Evening",
        "scene Quiet",
    ] {
        assert!(items.contains(&held), "{held} not reported: {items:?}");
    }
    let after = stub.owners();
    assert_eq!(after.logical_outputs, before.logical_outputs);
    assert_eq!(after.zones, before.zones);
    assert_eq!(after.scenes, before.scenes, "the device's own scenes stay");
    assert_eq!(
        after.playlists, before.playlists,
        "the device's own Morning stays"
    );
    for (_, verb, payload) in stub.calls() {
        let words: Vec<&str> = verb
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .split('_')
            .collect();
        for word in ["remove", "delete", "clear", "reset", "restore", "forget"]
        {
            assert!(!words.contains(&word), "import sent {verb}");
        }
        if verb == "playlist.import_file" {
            assert_eq!(payload["overwrite"], false);
        }
    }
}

/// Rows the playlist owner skips are reported per row.
#[tokio::test]
async fn skipped_playlist_rows_are_reported() {
    let mut owners = Owners::set_up();
    owners.playlists = vec![(
        "Old".into(),
        "#EXTM3U\nGONE/x.flac\nINTERNAL/y.flac\n".into(),
    )];
    let (backup, _) = export_from(owners).await;
    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup).await.unwrap();
    let rows: Vec<&Value> = refused
        .iter()
        .filter(|r| r["domain"] == "playlists")
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["item"], "playlist Old row GONE/x.flac");
    assert_eq!(rows[0]["reason"], "not in the library");
}

/// A backup whose own version is not 1, or that does not parse, is
/// refused before anything is sent to an owner.
#[tokio::test]
async fn a_foreign_or_broken_backup_is_refused_before_any_write() {
    let (backup, _) = export_from(Owners::set_up()).await;
    let mut v2 = backup.clone();
    v2["v"] = json!(2);
    let mut broken = backup.clone();
    broken["config"]["zones"] = json!("not a list");
    let mut unversioned = backup.clone();
    unversioned.as_object_mut().unwrap().remove("v");
    for bad in [v2, broken, unversioned] {
        let stub = Stub::new(Owners::empty());
        let r = import_into(&stub, bad).await;
        assert!(matches!(r, Err(PluginError::Permanent(_))), "{r:?}");
        assert!(stub.calls().is_empty(), "an owner was called");
    }
}

/// The refusal for a backup of another version says the number it
/// found, in words, not the debug form of an `Option` (`Some(2)`). A
/// backup with no whole-number version says it is missing.
#[tokio::test]
async fn the_version_refusal_names_the_version_in_words() {
    let (backup, _) = export_from(Owners::set_up()).await;
    let mut v2 = backup.clone();
    v2["v"] = json!(2);
    let mut unversioned = backup.clone();
    unversioned.as_object_mut().unwrap().remove("v");
    let mut textual = backup.clone();
    textual["v"] = json!("1");
    for (bad, want) in [
        (
            v2,
            "import_backup: backup version 2 unsupported; expected 1",
        ),
        (
            unversioned,
            "import_backup: backup version missing; expected 1",
        ),
        (textual, "import_backup: backup version missing; expected 1"),
    ] {
        let stub = Stub::new(Owners::empty());
        match import_into(&stub, bad).await {
            Err(PluginError::Permanent(msg)) => {
                assert_eq!(msg, want);
                assert!(!msg.contains("Some("), "{msg}");
                assert!(!msg.contains("None"), "{msg}");
            }
            other => panic!("expected Permanent, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn without_the_dispatcher_both_verbs_refuse() {
    let mut p = BackupPlugin::new();
    p.loaded = true;
    for r in [
        req(VERB_EXPORT, json!({ "v": 1 })),
        req(VERB_IMPORT, json!({ "v": 1, "backup": { "v": 1 } })),
    ] {
        match p.handle_request(&r).await {
            Err(PluginError::Permanent(msg)) => {
                assert!(msg.contains("dispatcher"), "{msg}")
            }
            other => panic!("expected Permanent, got {other:?}"),
        }
    }
}

// ----- favourites, empty playlists, the alarm, output_device -----

/// The favourites list is exported as the playlist `__favourites__`
/// and goes back one row at a time through the favourites shelf, in
/// order. The playlist owner is never asked to import it.
#[tokio::test]
async fn favourites_go_back_through_the_favourites_shelf() {
    let (backup, _) = export_from(Owners::set_up()).await;
    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    let held = stub
        .owners()
        .playlists
        .into_iter()
        .find(|(n, _)| n == "__favourites__")
        .expect("favourites went back")
        .1;
    assert_eq!(
        held,
        "#EXTM3U\n#PLAYLIST:__favourites__\nINTERNAL/a.flac\nNAS/x/b.flac\n"
    );
    let adds: Vec<Value> = stub
        .calls()
        .into_iter()
        .filter(|(s, v, _)| {
            s == "audio.favourites" && v == "favourites.add_favourite"
        })
        .map(|(_, _, p)| p["uri"].clone())
        .collect();
    assert_eq!(adds, [json!("INTERNAL/a.flac"), json!("NAS/x/b.flac")]);
    for (_, verb, payload) in stub.calls() {
        if verb == "playlist.import_file" {
            assert_ne!(payload["name"], "__favourites__");
        }
    }
}

/// A favourite the favourites owner refuses is reported by row, and the
/// rest still go back. One the device already holds is not a refusal.
#[tokio::test]
async fn a_favourite_the_owner_refuses_is_reported_by_row() {
    let mut owners = Owners::set_up();
    owners.playlists.retain(|(n, _)| n != "__favourites__");
    owners.playlists.push((
        "__favourites__".into(),
        "#EXTM3U\n#PLAYLIST:__favourites__\nGONE/x.flac\nINTERNAL/a.flac\n"
            .into(),
    ));
    let (backup, _) = export_from(owners).await;
    let mut holding = Owners::empty();
    holding.playlists.push((
        "__favourites__".into(),
        "#EXTM3U\n#PLAYLIST:__favourites__\nINTERNAL/a.flac\n".into(),
    ));
    let stub = Stub::new(holding);
    let refused = import_into(&stub, backup).await.unwrap();
    let rows: Vec<&Value> = refused
        .iter()
        .filter(|r| r["item"].as_str().unwrap().starts_with("favourite"))
        .collect();
    assert_eq!(rows.len(), 1, "{refused:?}");
    assert_eq!(rows[0]["item"], "favourite GONE/x.flac");
    assert_eq!(rows[0]["domain"], "playlists");
}

/// A playlist with no rows goes back as an empty playlist, made, not
/// imported. An empty list of favourites asks nothing of anyone.
#[tokio::test]
async fn an_empty_playlist_goes_back_empty() {
    let mut owners = Owners::set_up();
    owners.playlists.retain(|(n, _)| n != "__favourites__");
    owners.playlists.push((
        "__favourites__".into(),
        "#EXTM3U\n#PLAYLIST:__favourites__\n".into(),
    ));
    let (backup, _) = export_from(owners).await;
    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    let after = stub.owners();
    let quiet = after.playlists.iter().find(|(n, _)| n == "Quiet").unwrap();
    assert_eq!(quiet.1, "#EXTM3U\n#PLAYLIST:Quiet\n");
    assert!(
        !after.playlists.iter().any(|(n, _)| n == "__favourites__"),
        "no favourites to add, none made"
    );
    let created: Vec<Value> = stub
        .calls()
        .into_iter()
        .filter(|(_, v, _)| v == "playlist.create_playlist")
        .map(|(_, _, p)| p["name"].clone())
        .collect();
    assert_eq!(created, [json!("Quiet")]);
    for (_, verb, payload) in stub.calls() {
        if verb == "playlist.import_file" {
            assert_ne!(payload["name"], "Quiet");
        }
        assert_ne!(verb, "favourites.add_favourite");
    }
}

/// A name the device already holds is refused for an empty playlist as
/// for any other.
#[tokio::test]
async fn an_empty_playlist_the_device_holds_is_reported() {
    let (backup, _) = export_from(Owners::set_up()).await;
    let mut holding = Owners::empty();
    holding
        .playlists
        .push(("Quiet".into(), "#EXTM3U\n#PLAYLIST:Quiet\n".into()));
    let stub = Stub::new(holding);
    let refused = import_into(&stub, backup).await.unwrap();
    let items: Vec<&str> = refused
        .iter()
        .map(|r| r["item"].as_str().unwrap())
        .collect();
    assert_eq!(items, ["playlist Quiet"], "{refused:?}");
}

/// The alarm is read on export, `null` when none is set, and set on
/// import with the fields it was read with.
#[tokio::test]
async fn the_alarm_is_exported_and_set_on_import() {
    let (backup, _) = export_from(Owners::set_up()).await;
    assert_eq!(
        backup["settings"]["alarm"],
        json!({ "weekdays": ["mon", "fri"], "time": "06:30", "playlist_name": "Morning" })
    );
    let (none, _) = export_from(Owners::empty()).await;
    assert_eq!(none["settings"]["alarm"], Value::Null);

    let stub = Stub::new(Owners::empty());
    import_into(&stub, backup).await.unwrap();
    let sets: Vec<Value> = stub
        .calls()
        .into_iter()
        .filter(|(s, v, _)| s == "audio.alarm" && v == "alarm.set")
        .map(|(_, _, p)| p)
        .collect();
    assert_eq!(
        sets,
        [json!({
            "v": 1, "weekdays": ["mon", "fri"], "time": "06:30",
            "playlist_name": "Morning",
        })]
    );
    let stub = Stub::new(Owners::empty());
    import_into(&stub, none).await.unwrap();
    assert!(
        !stub.verbs().iter().any(|v| v == "alarm.set"),
        "no alarm, none set"
    );
}

/// A backup taken before the alarm was part of one has no `alarm`
/// key. It goes back as it always did and sets no alarm.
#[tokio::test]
async fn a_backup_without_an_alarm_key_still_goes_back() {
    let (mut backup, _) = export_from(Owners::set_up()).await;
    backup["settings"].as_object_mut().unwrap().remove("alarm");
    let mut holding = Owners::empty();
    holding.alarm = Some(
        json!({ "weekdays": ["sun"], "time": "09:00", "playlist_name": "Mine" }),
    );
    let stub = Stub::new(holding);
    let refused = import_into(&stub, backup).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    assert!(!stub.verbs().iter().any(|v| v == "alarm.set"));
    assert_eq!(stub.owners().alarm.unwrap()["playlist_name"], "Mine");
}

/// An alarm its owner refuses is reported and nothing else is lost.
#[tokio::test]
async fn an_alarm_the_owner_refuses_is_reported() {
    let stub = Arc::new(Stub {
        owners: Mutex::new(Owners::empty()),
        calls: Mutex::new(Vec::new()),
        broken: Some("alarm.set"),
    });
    let (backup, _) = export_from(Owners::set_up()).await;
    let refused = import_into(&stub, backup).await.unwrap();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0]["domain"], "settings");
    assert_eq!(refused[0]["item"], "alarm");
}

/// `output_device` goes back only if the device has that output, named
/// as the delivery plugin reads a descriptor: `hw:N,M`, `hw:CARD=id,DEV=M`
/// or a bare card. The empty default always goes back.
#[tokio::test]
async fn output_device_goes_back_only_if_the_device_has_it() {
    let (base, _) = export_from(Owners::set_up()).await;
    let with = |device: &str| {
        let mut b = base.clone();
        b["settings"]["record"]["output_device"] = json!(device);
        b
    };
    for (device, goes_back) in [
        ("hw:1,0", true),
        ("hw:CARD=card1,DEV=0", true),
        ("hw:CARD=Card0", true),
        ("hw:1", true),
        ("card1", true),
        ("", true),
        ("hw:9,9", false),
        ("hw:1,3", false),
        ("hw:CARD=Gone,DEV=0", false),
        ("nonsense", false),
    ] {
        let stub = Stub::new(Owners::empty());
        let refused = import_into(&stub, with(device)).await.unwrap();
        let named = refused.iter().any(|r| r["item"] == "output_device");
        assert_eq!(named, !goes_back, "{device:?}: {refused:?}");
        let sent = stub
            .verbs()
            .iter()
            .any(|v| v == "options.set_output_device");
        assert_eq!(sent, goes_back, "{device:?}: sent={sent}");
        let stored = stub.owners().record["output_device"].clone();
        if goes_back {
            assert_eq!(stored, json!(device), "{device:?}");
        } else {
            assert_eq!(stored, json!(""), "the device's own value stays");
        }
    }
}

/// Outputs the device cannot list: the value is not applied, and the
/// reason says why.
#[tokio::test]
async fn an_unreadable_output_list_leaves_output_device_alone() {
    let stub = Arc::new(Stub {
        owners: Mutex::new(Owners::empty()),
        calls: Mutex::new(Vec::new()),
        broken: Some("delivery.list_outputs"),
    });
    let (backup, _) = export_from(Owners::set_up()).await;
    let refused = import_into(&stub, backup).await.unwrap();
    let row = refused
        .iter()
        .find(|r| r["item"] == "output_device")
        .expect("reported");
    assert!(row["reason"].as_str().unwrap().contains("could not check"));
    assert_eq!(stub.owners().record["output_device"], "");
}

// ----- the mixer -----

/// The three mixer fields, as the settings record carries them.
fn with_mixer(base: &Value, kind: &str, device: &str, control: &str) -> Value {
    let mut b = base.clone();
    b["settings"]["record"]["mixer_type"] = json!(kind);
    b["settings"]["record"]["mixer_device"] = json!(device);
    b["settings"]["record"]["mixer_control"] = json!(control);
    b
}

fn mixer_setters(stub: &Stub) -> Vec<String> {
    stub.verbs()
        .into_iter()
        .filter(|v| v.starts_with("options.set_mixer_"))
        .collect()
}

/// A mixer the device has goes back whole, in its order.
#[tokio::test]
async fn a_mixer_the_device_has_goes_back_whole() {
    let (base, _) = export_from(Owners::set_up()).await;
    for (device, control) in [
        ("hw:1", "PCM"),
        ("hw:1", "Digital"),
        ("hw:CARD=card1", "PCM"),
        ("hw:1,0", "PCM"),
        ("card1", "PCM"),
    ] {
        let stub = Stub::new(Owners::empty());
        let refused =
            import_into(&stub, with_mixer(&base, "hardware", device, control))
                .await
                .unwrap();
        assert!(refused.is_empty(), "{device} {control}: {refused:?}");
        assert_eq!(mixer_setters(&stub).len(), 3, "{device} {control}");
        let rec = stub.owners().record;
        assert_eq!(rec["mixer_type"], "hardware");
        assert_eq!(rec["mixer_device"], json!(device));
        assert_eq!(rec["mixer_control"], json!(control));
    }
}

/// A mixer the device lacks is refused as one item that names it, none
/// of the three goes back, and the device keeps its own mixer.
#[tokio::test]
async fn a_mixer_the_device_lacks_is_refused_whole_and_its_own_stays() {
    let (base, _) = export_from(Owners::set_up()).await;
    for (kind, device, control) in [
        ("hardware", "hw:3", "Digital"),
        ("hardware", "hw:1", "Nope"),
        ("hardware", "hw:CARD=Gone", "PCM"),
        ("hardware", "hw:0", "PCM"),
        ("software", "hw:3", "Digital"),
    ] {
        let stub = Stub::new(Owners::empty());
        let refused =
            import_into(&stub, with_mixer(&base, kind, device, control))
                .await
                .unwrap();
        let rows: Vec<&Value> =
            refused.iter().filter(|r| r["item"] == "mixer").collect();
        assert_eq!(rows.len(), 1, "{kind} {device} {control}: {refused:?}");
        assert_eq!(rows[0]["domain"], "settings");
        let reason = rows[0]["reason"].as_str().unwrap();
        assert!(
            reason.contains(device) && reason.contains(control),
            "the reason names the mixer: {reason}"
        );
        assert!(
            !refused.iter().any(|r| {
                ["mixer_type", "mixer_device", "mixer_control"]
                    .contains(&r["item"].as_str().unwrap())
            }),
            "the three are not reported one by one: {refused:?}"
        );
        assert!(
            mixer_setters(&stub).is_empty(),
            "{kind} {device} {control}: none of the three is sent"
        );
        let rec = stub.owners().record;
        assert_eq!(rec["mixer_type"], "software", "its own stays");
        assert_eq!(rec["mixer_device"], "");
        assert_eq!(rec["mixer_control"], "");
    }
}

/// A software mixer that names nothing needs nothing from the device.
#[tokio::test]
async fn a_software_mixer_naming_nothing_always_goes_back() {
    let (base, _) = export_from(Owners::set_up()).await;
    let mut holding = Owners::empty();
    holding.record["mixer_type"] = json!("hardware");
    holding.record["mixer_device"] = json!("hw:0");
    holding.record["mixer_control"] = json!("Master");
    holding.mixers = Vec::new(); // the device can list nothing
    let stub = Stub::new(holding);
    let refused = import_into(&stub, with_mixer(&base, "software", "", ""))
        .await
        .unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(mixer_setters(&stub).len(), 3);
    assert!(
        !stub.verbs().iter().any(|v| v == "delivery.list_mixers"),
        "nothing to check, nothing asked"
    );
    assert_eq!(stub.owners().record["mixer_type"], "software");
}

/// Hardware with no device or no control is not a mixer any device has.
#[tokio::test]
async fn a_hardware_mixer_without_a_device_or_control_is_refused() {
    let (base, _) = export_from(Owners::set_up()).await;
    for (device, control) in [("", "PCM"), ("hw:1", ""), ("", "")] {
        let stub = Stub::new(Owners::empty());
        let refused =
            import_into(&stub, with_mixer(&base, "hardware", device, control))
                .await
                .unwrap();
        let row = refused
            .iter()
            .find(|r| r["item"] == "mixer")
            .unwrap_or_else(|| panic!("{device:?} {control:?}: {refused:?}"));
        assert!(
            row["reason"]
                .as_str()
                .unwrap()
                .contains("no complete device"),
            "{row:?}"
        );
        assert!(
            !stub.verbs().iter().any(|v| v == "delivery.list_mixers"),
            "an incomplete mixer is refused without asking the device"
        );
        assert!(mixer_setters(&stub).is_empty());
        assert_eq!(stub.owners().record["mixer_type"], "software");
    }
}

/// A device that cannot list its mixers does not guess: the mixer is
/// left alone and the reason says why.
#[tokio::test]
async fn an_unreadable_mixer_list_leaves_the_mixer_alone() {
    let stub = Arc::new(Stub {
        owners: Mutex::new(Owners::empty()),
        calls: Mutex::new(Vec::new()),
        broken: Some("delivery.list_mixers"),
    });
    let (backup, _) = export_from(Owners::set_up()).await;
    let refused = import_into(&stub, backup).await.unwrap();
    let row = refused
        .iter()
        .find(|r| r["item"] == "mixer")
        .expect("reported");
    assert!(row["reason"].as_str().unwrap().contains("could not check"));
    assert!(mixer_setters(&stub).is_empty());
    assert_eq!(stub.owners().record["mixer_type"], "software");
}

/// The card is read once, by the token the descriptor names, before any
/// of the three is sent; the rest of the record is not held back.
#[tokio::test]
async fn the_mixer_is_checked_once_before_it_is_sent_and_the_rest_goes_back() {
    let (base, _) = export_from(Owners::set_up()).await;
    let stub = Stub::new(Owners::empty());
    let refused =
        import_into(&stub, with_mixer(&base, "hardware", "hw:1", "PCM"))
            .await
            .unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    let calls = stub.calls();
    let asked: Vec<&Value> = calls
        .iter()
        .filter(|(_, v, _)| v == "delivery.list_mixers")
        .map(|(_, _, p)| p)
        .collect();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["card"], "1");
    let verbs = stub.verbs();
    let at = |v: &str| verbs.iter().position(|x| x == v).unwrap();
    assert!(at("delivery.list_mixers") < at("options.set_mixer_device"));

    let stub = Stub::new(Owners::empty());
    let refused =
        import_into(&stub, with_mixer(&base, "hardware", "hw:3", "Digital"))
            .await
            .unwrap();
    assert_eq!(refused.iter().filter(|r| r["item"] == "mixer").count(), 1);
    assert_eq!(
        stub.owners().record["crossfade_seconds"],
        json!(4),
        "the rest of the record went back"
    );
}

// ----- the language and the timezone -----

/// The locale is read on export, as the owners answer it.
#[tokio::test]
async fn the_locale_is_exported() {
    let mut owners = Owners::set_up();
    owners.timezone = "Asia/Kolkata".into();
    let (backup, stub) = export_from(owners).await;
    assert_eq!(
        backup["settings"]["locale"],
        json!({ "language": "en", "timezone": "Asia/Kolkata" })
    );
    let gets: Vec<String> = stub
        .verbs()
        .into_iter()
        .filter(|v| v == "language.get" || v == "timezone.get")
        .collect();
    assert_eq!(gets, ["language.get", "timezone.get"]);
}

/// A language or zone the device already holds is not sent, and a
/// restore onto it reports nothing.
#[tokio::test]
async fn a_locale_the_device_holds_is_not_sent() {
    let (backup, _) = export_from(Owners::set_up()).await;
    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    let verbs = stub.verbs();
    assert!(!verbs.iter().any(|v| v == "language.set"), "{verbs:?}");
    assert!(
        !verbs.iter().any(|v| v == "timezone.set"),
        "no apply, no wait, no alarm reschedule for nothing: {verbs:?}"
    );
}

/// A language the device has a catalogue for goes back, whatever the
/// case; one it has none for is reported with the language in force and
/// the device's own language stays.
#[tokio::test]
async fn a_language_goes_back_or_is_reported() {
    let mut source = Owners::set_up();
    source.language = "fr-CA".into();
    let (backup, _) = export_from(source).await;

    let mut has = Owners::empty();
    has.catalogues = vec!["en".into(), "fr-CA".into()];
    let stub = Stub::new(has);
    let refused = import_into(&stub, backup.clone()).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(stub.owners().language, "fr-CA");

    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup).await.unwrap();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0]["domain"], "settings");
    assert_eq!(refused[0]["item"], "language");
    let reason = refused[0]["reason"].as_str().unwrap();
    assert!(
        reason.contains("fr-CA") && reason.contains("\"en\""),
        "{reason}"
    );
    assert_eq!(stub.owners().language, "en", "the device's own stays");
}

/// The zone is attempted through the owner. Dispatched by the backup it
/// carries no `system_admin`, so the owner refuses; the restore reports
/// the zone from the backup with the owner's reason, and the device's
/// zone stays. Nothing else is lost.
#[tokio::test]
async fn a_zone_the_owner_refuses_is_reported_with_its_value() {
    let mut source = Owners::set_up();
    source.timezone = "Asia/Kolkata".into();
    let (backup, _) = export_from(source).await;
    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup).await.unwrap();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0]["item"], "timezone");
    let reason = refused[0]["reason"].as_str().unwrap();
    assert!(reason.contains("Asia/Kolkata"), "{reason}");
    assert!(reason.contains("system_admin"), "{reason}");
    assert_eq!(
        stub.owners().timezone,
        "Europe/London",
        "the device's own stays"
    );
    assert_eq!(
        stub.verbs().iter().filter(|v| *v == "timezone.set").count(),
        1,
        "attempted once"
    );
    assert_eq!(stub.owners().playlists.len(), 4, "the rest went back");
}

/// If the owner accepts, as a framework that carried the operator's
/// sitting would, the zone goes back with no change here, before the
/// alarm; a zone the host does not hold is reported.
#[tokio::test]
async fn a_zone_the_owner_accepts_goes_back_before_the_alarm() {
    let mut source = Owners::set_up();
    source.timezone = "Asia/Kolkata".into();
    let (backup, _) = export_from(source).await;
    let mut open = Owners::empty();
    open.zone_gated = false;
    let stub = Stub::new(open);
    let refused = import_into(&stub, backup.clone()).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(stub.owners().timezone, "Asia/Kolkata");
    let verbs = stub.verbs();
    let at = |v: &str| verbs.iter().position(|x| x == v).unwrap();
    assert!(at("timezone.set") < at("alarm.set"), "{verbs:?}");

    let mut lacking = Owners::empty();
    lacking.zone_gated = false;
    lacking.host_zones = vec!["Europe/London".into()];
    let stub = Stub::new(lacking);
    let refused = import_into(&stub, backup).await.unwrap();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0]["item"], "timezone");
    assert!(refused[0]["reason"]
        .as_str()
        .unwrap()
        .contains("does not hold"));
    assert_eq!(stub.owners().timezone, "Europe/London");
}

/// A backup taken before the locale was part of one has no `locale`
/// key. It goes back as it did and touches neither.
#[tokio::test]
async fn a_backup_without_a_locale_still_goes_back() {
    let (mut backup, _) = export_from(Owners::set_up()).await;
    backup["settings"].as_object_mut().unwrap().remove("locale");
    let mut other = Owners::empty();
    other.timezone = "Asia/Kolkata".into();
    let stub = Stub::new(other);
    let refused = import_into(&stub, backup).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    assert!(!stub
        .verbs()
        .iter()
        .any(|v| v.starts_with("language.") || v.starts_with("timezone.")));
    assert_eq!(stub.owners().timezone, "Asia/Kolkata");
}

// ----- scenes -----

/// A scene is read whole, with `scene.get`, one call per name
/// `scene.list` gave.
#[tokio::test]
async fn scenes_are_exported_whole() {
    let owners = Owners::set_up();
    let (backup, stub) = export_from(owners.clone()).await;
    assert_eq!(backup["config"]["scenes"], json!(owners.scenes));
    let gets: Vec<Value> = stub
        .calls()
        .into_iter()
        .filter(|(_, v, _)| v == "scene.get")
        .map(|(_, _, p)| p["name"].clone())
        .collect();
    assert_eq!(gets, [json!("Evening"), json!("Quiet")]);
    let (none, _) = export_from(Owners::empty()).await;
    assert_eq!(none["config"]["scenes"], json!([]));
}

/// A restore stores scenes as given and recalls nothing: the live zones
/// are the ones the zones import made, and no verb that saves, recalls
/// or removes a scene is sent.
#[tokio::test]
async fn a_restore_stores_scenes_and_never_recalls_one() {
    let (backup, _) = export_from(Owners::set_up()).await;
    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    for (_, verb, payload) in stub.calls() {
        assert!(
            !["scene.save", "scene.recall", "scene.remove"]
                .contains(&verb.as_str()),
            "a restore sent {verb}"
        );
        if verb == "scene.put" {
            assert!(payload.get("overwrite").is_none(), "{payload}");
        }
    }
    let after = stub.owners();
    assert_eq!(after.zones.len(), 1, "the zones import made the live zones");
    assert_eq!(after.zones[0]["name"], "Downstairs");
}

/// A scene that names a logical output the backup does not carry is
/// reported and not put; one the owner refuses, as one the device holds,
/// is reported too, and the rest still go back.
#[tokio::test]
async fn a_scene_that_cannot_go_back_is_reported() {
    let (mut backup, _) = export_from(Owners::set_up()).await;
    backup["config"]["scenes"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "name": "Stale",
            "zones": [{
                "id": "zone:8", "name": "Gone", "logical_output_ids": ["logical:99"],
                "eq": { "engaged": false, "bands": [flat()] },
            }],
        }));
    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup.clone()).await.unwrap();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0]["domain"], "config");
    assert_eq!(refused[0]["item"], "scene Stale");
    assert_eq!(
        refused[0]["reason"],
        "its logical output logical:99 did not go back"
    );
    assert_eq!(stub.owners().scenes.len(), 2, "the others went back");

    // The owner's own refusal is reported with its reason.
    let stub = Arc::new(Stub {
        owners: Mutex::new(Owners::empty()),
        calls: Mutex::new(Vec::new()),
        broken: Some("scene.put"),
    });
    let refused = import_into(&stub, backup).await.unwrap();
    let items: Vec<&str> = refused
        .iter()
        .map(|r| r["item"].as_str().unwrap())
        .collect();
    assert!(items.contains(&"scene Evening"), "{items:?}");
    assert!(items.contains(&"scene Quiet"), "{items:?}");
}

/// A backup taken before scenes were part of one has no `scenes` key.
/// It goes back as it did and puts no scene.
#[tokio::test]
async fn a_backup_without_scenes_still_goes_back() {
    let (mut backup, _) = export_from(Owners::set_up()).await;
    backup["config"].as_object_mut().unwrap().remove("scenes");
    let stub = Stub::new(Owners::empty());
    let refused = import_into(&stub, backup).await.unwrap();
    assert!(refused.is_empty(), "{refused:?}");
    assert!(!stub.verbs().iter().any(|v| v.starts_with("scene.")));
}

// ----- the 16 MiB bound -----

/// The backup's size as the bound measures it: the object written
/// as compact UTF-8 JSON.
fn compact_len(backup: &Value) -> usize {
    serde_json::to_vec(backup).unwrap().len()
}

/// Owners whose export is exactly `size` bytes as compact JSON:
/// the set-up owners plus one playlist padded with ASCII.
async fn owners_exporting(size: usize) -> Owners {
    let mut owners = Owners::set_up();
    owners.playlists.push(("Pad".to_string(), String::new()));
    let (backup, _) = export_from(owners.clone()).await;
    let pad = size - compact_len(&backup);
    owners.playlists.last_mut().unwrap().1 = "a".repeat(pad);
    owners
}

/// Pin: export over the bound is Permanent and answers no backup.
/// At exactly 16 MiB of compact JSON the backup is answered whole;
/// one byte more and the export is refused as Permanent, with no
/// backup and nothing cut short. The measure is the backup object,
/// not the response around it.
#[tokio::test]
async fn export_over_the_bound_is_permanent_and_answers_no_backup() {
    assert_eq!(MAX_BACKUP_BYTES, 16 * 1_048_576);

    let at = owners_exporting(MAX_BACKUP_BYTES).await;
    let (backup, _) = export_from(at.clone()).await;
    assert_eq!(compact_len(&backup), MAX_BACKUP_BYTES);
    assert_eq!(
        backup["playlists"].as_array().unwrap().last().unwrap()["m3u"],
        json!(at.playlists.last().unwrap().1),
        "the backup at the bound was cut short"
    );

    let over = owners_exporting(MAX_BACKUP_BYTES + 1).await;
    let stub = Stub::new(over);
    match plugin_on(&stub)
        .handle_request(&req(VERB_EXPORT, json!({ "v": 1 })))
        .await
    {
        Err(PluginError::Permanent(msg)) => {
            assert!(msg.contains("over the bound"), "{msg}");
            assert!(msg.contains(&(MAX_BACKUP_BYTES + 1).to_string()), "{msg}");
        }
        other => panic!("expected Permanent and no backup, got {other:?}"),
    }
}

/// Pin: import over the bound is Permanent and calls no owner. One
/// byte over 16 MiB of compact JSON is refused before the version is
/// checked: a backup over the bound with a wrong `v`, or one that
/// would not parse, is too large, not an unsupported version. At
/// exactly 16 MiB the backup goes back.
#[tokio::test]
async fn import_over_the_bound_is_permanent_and_calls_no_owner() {
    let (base, _) = export_from(Owners::set_up()).await;
    let padded = |size: usize, edit: &dyn Fn(&mut Value)| {
        let mut b = base.clone();
        edit(&mut b);
        b["playlists"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "Pad", "m3u": "" }));
        let pad = size - compact_len(&b);
        b["playlists"].as_array_mut().unwrap().last_mut().unwrap()["m3u"] =
            json!("a".repeat(pad));
        assert_eq!(compact_len(&b), size);
        b
    };

    let over = [
        padded(MAX_BACKUP_BYTES + 1, &|_| {}),
        padded(MAX_BACKUP_BYTES + 1, &|b| b["v"] = json!(2)),
        padded(MAX_BACKUP_BYTES + 1, &|b| {
            b["config"]["zones"] = json!("not a list")
        }),
    ];
    for backup in over {
        let stub = Stub::new(Owners::empty());
        match import_into(&stub, backup).await {
            Err(PluginError::Permanent(msg)) => {
                assert!(msg.contains("over the bound"), "{msg}");
                assert!(!msg.contains("unsupported"), "{msg}");
            }
            other => panic!("expected Permanent, got {other:?}"),
        }
        assert!(stub.calls().is_empty(), "an owner was called");
    }

    let stub = Stub::new(Owners::empty());
    import_into(&stub, padded(MAX_BACKUP_BYTES, &|_| {}))
        .await
        .expect("a backup at the bound goes back");
    assert!(!stub.calls().is_empty());
}

// ----- pin: no music file, no share secret, no share add -----

/// Pin: a backup holds no music file and no share secret, and
/// nothing reaches the shares shelf. The export reads only the four
/// owners' read verbs, and its playlists are the owner's text. A
/// hand-edited backup carrying shares, or a secret, is imported
/// without either reaching an owner. No source this crate ships
/// names the shares shelf, a password, a credential, or the file
/// system.
#[tokio::test]
async fn no_music_file_no_share_secret_and_no_share_add() {
    let (backup, stub) = export_from(Owners::set_up()).await;
    let text = backup.to_string();
    for word in ["password", "credential", "secret", "share"] {
        assert!(
            !text.to_lowercase().contains(word),
            "the backup names {word:?}"
        );
    }
    for p in backup["playlists"].as_array().unwrap() {
        let keys: Vec<&String> = p.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["m3u", "name"],
            "a playlist is its name and its text"
        );
    }
    assert!(stub
        .calls()
        .iter()
        .all(|(_, v, _)| READS.contains(&v.as_str())));

    let mut doctored = backup.clone();
    doctored["shares"] = json!([{
        "alias": "nas", "fstype": "cifs", "host": "10.0.0.2", "path": "music",
        "credentials": { "kind": "user_password", "username": "u", "password": "p" },
    }]);
    doctored["config"]["password"] = json!("p");
    let stub = Stub::new(Owners::empty());
    import_into(&stub, doctored).await.unwrap();
    for (shelf, verb, payload) in stub.calls() {
        assert!(!shelf.starts_with("networking"), "import reached {shelf}");
        assert!(!verb.starts_with("network."), "import sent {verb}");
        assert!(
            !payload.to_string().contains("\"p\""),
            "the secret reached {verb}"
        );
    }

    for (file, source) in [
        ("src/lib.rs", include_str!("lib.rs")),
        (
            "src/bin/system-backup-wire.rs",
            include_str!("bin/system-backup-wire.rs"),
        ),
    ] {
        for token in [
            "network.share",
            "networking",
            "password",
            "credential",
            "std::fs",
            "tokio::fs",
            "File::",
            "read_dir",
            "/var/lib/evo",
            "remove_logical_output",
            "scene.save",
            "scene.recall",
            "scene.remove",
            "delete_",
            "reset_to_defaults",
            "restore_last_known_good",
            "\"overwrite\": true",
        ] {
            assert!(!source.contains(token), "{file} names {token:?}");
        }
        // A restore never removes a zone. The one verb of that name it
        // may use is the one that trims a restored zone's extra EQ
        // bands, so every mention of `zone.remove` must be that verb.
        assert_eq!(
            source.matches("zone.remove").count(),
            source.matches("zone.remove_eq_band").count(),
            "{file} names a zone removal other than the band trim"
        );
    }
}
