// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0

//! Operator-options → asound.conf drop-in renderer.
//!
//! The reference distribution's `/etc/asound.conf` template
//! defines a baseline `pcm.evo` chain: `plug → hw:CARD=DAC,DEV=0`.
//! Operator-tunable settings (mixer type, output device, sample
//! rate target) live in the `audio.options.settings` subject the
//! `org.evoframework.playback.options` plugin publishes. This
//! module computes the canonical asound.conf body that overrides
//! the baseline when one or more settings deviate from the
//! defaults the bootstrap-installed asound.conf encodes.
//!
//! ## Drop-in mechanism
//!
//! The framework's bootstrap script installs the baseline
//! asound.conf with a trailing `<</etc/asound.d/evo-options.conf>>`
//! include directive (ALSA's standard config-file inclusion).
//! ALSA reads drop-ins LAST, so any name defined here overrides
//! the base. This module renders the drop-in body; the plugin's
//! observer task atomically writes it on every operator settings
//! change. ALSA re-reads `/etc/asound.conf` (and every included
//! drop-in) on each PCM open, so the running playback chain
//! picks up the new pipeline on the next play / pause-resume
//! cycle. No daemon-level recycle is required.
//!
//! ## Why a renderer (not direct edits to /etc/asound.conf)
//!
//! Two writers for one file is the "parallel truth" anti-pattern
//! the engineering bar refuses. The baseline asound.conf is
//! distribution-owned (bootstrap.sh writes it once at install
//! time); the drop-in is plugin-owned (the delivery.alsa plugin
//! writes it at runtime on every operator change). Each surface
//! has exactly one writer. The drop-in includes the canonical
//! `pcm.evo` definition with the operator-selected settings; the
//! baseline retains the no-options-set default so an absent
//! drop-in leaves audio working at the bootstrap-installed
//! pipeline.
//!
//! ## Render coverage
//!
//! The current release covers three operator settings:
//!
//! - `mixer_type` — `none` / `software` / `hardware`. Hardware
//!   binds a specific ALSA mixer control via the `softvol`
//!   plugin or direct `hw` control attachment; software inserts
//!   ALSA's `softvol` between `plug` and `hw`; none keeps the
//!   chain unmixed (volume is fixed at the source).
//! - `output_device` — the ALSA card descriptor the chain
//!   terminates at. Empty / unset defaults to `hw:CARD=DAC,DEV=0`
//!   (the bootstrap baseline). Concrete operator values are
//!   typed strings of the form `hw:CARD=<NAME>,DEV=<N>` or
//!   `hw:<INDEX>,<N>` — passed through verbatim into the chain.
//! - `resampling` — when present and `enabled = true`, inserts
//!   a `plug` rate-conversion step at the operator-supplied
//!   target rate; when absent or `enabled = false`, no
//!   conversion node is inserted (ALSA's default `plug`
//!   negotiates per-stream).
//!
//! DoP (DSD-over-PCM) lives at the source / playback warden
//! layer (mpd.conf `dop "yes"` / equivalent); the delivery
//! chain does not transform DoP-packed PCM, so the renderer
//! ignores the `dop` field. Volume-normalisation lives at the
//! playback warden (per-track / album LUFS); the renderer
//! ignores `volume_normalization` for the same reason.
//!
//! ## Testing strategy
//!
//! Pure-function renderer (no I/O). Per-variation snapshot tests
//! pin the exact output; an integration test in `lib.rs` wires
//! the observer body to call this renderer + an atomic-write
//! helper against a tempdir-backed path and asserts the file
//! contents match the renderer's output byte-for-byte.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

/// Operator-tunable settings extracted from the
/// `audio.options.settings` subject. The shape mirrors the
/// `org.evoframework.playback.options` plugin's persisted
/// Settings struct on the wire (per the subject schema declared
/// in `evo-catalogue-schemas/org.evoframework/audio/options.v2.toml`).
///
/// All fields are `Option`-typed so an incomplete subject state
/// (operator has only set some fields) renders the partial
/// pipeline correctly: unset fields fall through to the
/// bootstrap-installed baseline behaviour.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OptionsSettings {
    /// Mixer type the chain renders with. `None` means "operator
    /// has not chosen yet"; the renderer falls through to the
    /// bootstrap default (no mixer insertion).
    pub mixer_type: Option<MixerType>,
    /// ALSA mixer control name the hardware mixer attaches to.
    /// Used only when `mixer_type = Some(Hardware)`. Empty /
    /// unset with `mixer_type = Some(Hardware)` triggers the
    /// degrade-to-software path (per the audit's operator-
    /// visible safety net).
    pub mixer_control: Option<String>,
    /// Output device ALSA descriptor the chain terminates at.
    /// `None` means "use bootstrap default"; concrete values
    /// are passed through verbatim.
    pub output_device: Option<String>,
    /// Resampling settings. `None` means "no rate conversion
    /// node inserted"; `Some` inserts a `plug` rate-conversion
    /// step at the supplied target rate when `enabled = true`.
    pub resampling: Option<Resampling>,
    /// Bit-perfect (hog) device mode. `Some(true)` switches the
    /// chain to a direct `hw:` front-end with NO `plug` node
    /// (source bytes reach the DAC byte-identical; the open
    /// will fail if the source format does not match the
    /// terminus). `Some(false)` / `None` falls through to the
    /// `plug`-fronted path (operator-friendly default with
    /// automatic format conversion).
    pub exclusive_mode: Option<bool>,
}

/// Mixer-type discriminator. Mirrors the
/// `playback.options.set_mixer_type` request's argument
/// vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MixerType {
    /// No mixer; chain is `plug → hw:...`. Volume control is
    /// the source's responsibility (e.g. mpd's mixer).
    None,
    /// Software mixer; chain is `plug → softvol → hw:...`.
    /// ALSA's `softvol` plugin attenuates digitally; bit-perfect
    /// playback requires the operator to set the softvol level
    /// to 100% (or pick MixerType::None).
    Software,
    /// Hardware mixer; chain is `plug → hw:...` and operator
    /// volume gestures bind to a specific ALSA mixer control on
    /// the same card. Pure bit-perfect path when the mixer
    /// control passes through (no digital attenuation).
    Hardware,
}

/// Resampling configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resampling {
    /// `true` to insert an explicit `plug` rate-conversion node
    /// targeting `target_rate_hz`; `false` to omit the
    /// conversion entirely.
    pub enabled: bool,
    /// Target sample rate the rate-conversion node converts to.
    /// Common values: 44100, 48000, 88200, 96000, 176400,
    /// 192000. The renderer does not validate against host
    /// hardware support — operator-visible probe surface in
    /// `delivery.probe_hardware` is the validation path.
    pub target_rate_hz: u32,
}

/// Card descriptor the renderer falls through to when
/// `OptionsSettings.output_device` is unset and no baseline
/// `asound.conf` names a card. It is the reference hardware's
/// card (the I-Sabre DAC), so it is a last resort: on a host
/// that has no such card the device the chain must follow is the
/// one the bootstrap already wrote, which
/// [`baseline_output_device`] reads.
pub const DEFAULT_OUTPUT_DEVICE: &str = "hw:CARD=DAC,DEV=0";

/// The device the baseline `asound.conf` terminates `pcm.evo` at.
///
/// The bootstrap renders `pcm.evo_dac` (`type hw`, `card`,
/// `device`) with the card it found on the host. That block is
/// what the chain follows until an operator picks another
/// device, so an empty `output_device` means this card, not the
/// reference hardware's.
///
/// Returns `hw:CARD=<name>,DEV=<n>` (`hw:<n>,<m>` when the card
/// is an index), or `None` when the body has no `pcm.evo_dac`
/// block, the block is not `type hw`, names no card, or still
/// carries an unsubstituted template placeholder.
pub fn baseline_output_device(asound_conf: &str) -> Option<String> {
    let mut in_block = false;
    let mut depth = 0usize;
    let mut kind: Option<String> = None;
    let mut card: Option<String> = None;
    let mut device: Option<String> = None;
    for raw in asound_conf.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let body = if in_block {
            line
        } else {
            let Some(rest) = line.strip_prefix("pcm.evo_dac") else {
                continue;
            };
            let Some(after) = rest.trim_start().strip_prefix('{') else {
                continue;
            };
            in_block = true;
            depth = 1;
            after
        };
        if scan_block_line(body, &mut depth, &mut kind, &mut card, &mut device)
        {
            break;
        }
    }
    if kind.as_deref() != Some("hw") {
        return None;
    }
    let card = card.filter(|c| !c.is_empty() && !c.contains('@'))?;
    let device = device.unwrap_or_else(|| "0".to_string());
    if card.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("hw:{card},{device}"))
    } else {
        Some(format!("hw:CARD={card},DEV={device}"))
    }
}

/// One line inside the `pcm.evo_dac` block: records its
/// top-level `type`, `card` and `device`, and tracks the braces.
/// `true` when the block's closing brace was reached.
fn scan_block_line(
    line: &str,
    depth: &mut usize,
    kind: &mut Option<String>,
    card: &mut Option<String>,
    device: &mut Option<String>,
) -> bool {
    let line = line.trim();
    if *depth == 1 {
        let mut words = line.split_whitespace();
        if let (Some(key), Some(value)) = (words.next(), words.next()) {
            let value = value.trim_matches('"').trim_matches('\'');
            match key {
                "type" => *kind = Some(value.to_string()),
                "card" => *card = Some(value.to_string()),
                "device" => *device = Some(value.to_string()),
                _ => {}
            }
        }
    }
    *depth += line.matches('{').count();
    *depth = depth.saturating_sub(line.matches('}').count());
    *depth == 0
}

/// `settings` with an empty `output_device` resolved to the
/// baseline's `device`, so every consumer of the setting (the
/// drop-in render, the terminus the chain follows, the global
/// mixer's card) reads the same device. An operator's choice is
/// never replaced.
pub fn with_baseline_device(
    mut settings: OptionsSettings,
    device: &str,
) -> OptionsSettings {
    if settings
        .output_device
        .as_deref()
        .is_none_or(|d| d.is_empty())
    {
        settings.output_device = Some(device.to_string());
    }
    settings
}

/// Render target for the operator-options drop-in.
///
/// `Main` rewires the canonical producer PCM (`pcm.evo`) used by
/// receiver / standalone devices. `SourceLocal` rewires only the
/// source-host local-render PCM (`pcm.evo_local`) while leaving the
/// source producer path (`pcm.evo` -> loopback) untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderTarget {
    /// Render the standard `pcm.evo` override.
    Main,
    /// Render source-host local renderer (`pcm.evo_local`) override.
    SourceLocal,
}

/// Render the asound.conf drop-in body that overrides the
/// baseline `pcm.evo` chain with operator-selected settings.
///
/// Returns a complete, valid asound.conf fragment terminating
/// in a single trailing newline. Callers atomic-write this to
/// the drop-in path; ALSA picks it up on the next PCM open.
///
/// Determinism guarantees: same input renders byte-identical
/// output across calls. The function has no internal state and
/// no environment dependencies.
///
/// Production renders through [`render_drop_in_bound`], which
/// layers the output binding on; this and
/// [`render_drop_in_for_target`] are the binding-free shapes the
/// tests pin.
#[cfg(test)]
pub fn render_drop_in(settings: &OptionsSettings) -> String {
    render_drop_in_for_target(settings, RenderTarget::Main)
}

/// Render the asound.conf drop-in body targeting either the standard
/// producer PCM (`pcm.evo`) or the source-host local renderer PCM
/// (`pcm.evo_local`), with no output binding.
#[cfg(test)]
pub fn render_drop_in_for_target(
    settings: &OptionsSettings,
    target: RenderTarget,
) -> String {
    render_drop_in_bound(settings, target, &OutputBinding::Follow)
}

/// Where the chain terminates right now, on top of the operator's
/// settings. The output verbs (`delivery.play_output` and
/// `delivery.pause_output`) steer this; the options observer
/// renders through it too, so the drop-in on disk is one render
/// of one state whichever path asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum OutputBinding {
    /// No output verb has spoken: the chain terminates at the
    /// operator's `output_device`.
    #[default]
    Follow,
    /// The chain terminates at this ALSA output (`hw:N,M`),
    /// whatever the operator's `output_device` says.
    Output(String),
    /// The chain terminates nowhere: a `null` terminus. The
    /// output that was playing is paused and no other output
    /// starts in its place.
    Silent,
}

/// Render the drop-in for a target with an output binding
/// layered over the operator's settings.
///
/// `Follow` renders exactly what [`render_drop_in_for_target`]
/// renders. `Output(id)` renders the same chain with `id` as the
/// terminus. `Silent` renders the chain with a `null` terminus
/// (and a `null` front PCM in bit-perfect mode, where there is
/// no terminus node); the `ctl.evo` surface still binds to the
/// operator's card, because the global volume is not what was
/// paused.
pub fn render_drop_in_bound(
    settings: &OptionsSettings,
    target: RenderTarget,
    binding: &OutputBinding,
) -> String {
    let mut out = String::new();
    out.push_str(
        "# Auto-generated by org.evoframework.delivery.alsa\n\
         # at runtime from the audio.options.settings subject\n\
         # operator state. DO NOT EDIT BY HAND — the file is\n\
         # rewritten on every operator gesture against the\n\
         # playback.options plugin's settings surface.\n\n",
    );

    let front_pcm_name = match target {
        RenderTarget::Main => "evo",
        RenderTarget::SourceLocal => "evo_local",
    };
    let node_prefix = match target {
        RenderTarget::Main => "evo",
        RenderTarget::SourceLocal => "evo_local",
    };

    // The operator's card: what `ctl.evo` and the softvol
    // control bind to, whatever output the chain terminates at.
    let operator_device = settings
        .output_device
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_OUTPUT_DEVICE);
    // The terminus: the bound output when one is bound, the
    // operator's device otherwise. `None` is the null terminus.
    let output_device: Option<&str> = match binding {
        OutputBinding::Follow => Some(operator_device),
        OutputBinding::Output(id) => Some(id.as_str()),
        OutputBinding::Silent => None,
    };

    // Bit-perfect (exclusive / hog) mode short-circuits the
    // conversion-bearing chain: no `plug` front-end, no
    // resampling node, no `softvol` insertion — source bytes
    // reach the DAC byte-identical. Hardware-mixer mode remains
    // valid in bit-perfect (hardware mixers are analog or
    // transparent); software-mixer / resampling requests are
    // honoured by their absence from the rendered chain (the
    // operator visibly opted into bit-perfect, which is
    // architecturally exclusive of in-chain digital scaling
    // and rate conversion). Determinism is preserved: identical
    // inputs render byte-identical output.
    let exclusive_mode = settings.exclusive_mode.unwrap_or(false);

    // Resampling node (if requested AND not suppressed by
    // exclusive_mode): `plug` with the operator-selected target
    // rate. The node is named `pcm.evo_rate` and chains into the
    // mixer / hardware terminus.
    let resampling_node = if exclusive_mode {
        None
    } else {
        match &settings.resampling {
            Some(r) if r.enabled => Some(r.target_rate_hz),
            _ => None,
        }
    };

    // Mixer node naming + insertion. The renderer emits one of
    // three shapes:
    //
    //   - None    → pcm.evo = plug { slave = hw_terminus }
    //   - Software → pcm.evo = plug { slave = softvol → hw_terminus }
    //   - Hardware → pcm.evo = plug { slave = hw_terminus };
    //               operator-visible volume control attaches at
    //               the card's hardware mixer via the
    //               `ctl.evo` chain (already defined in the
    //               baseline asound.conf).
    //
    // In bit-perfect mode the Software branch collapses to None
    // (software gain is not bit-perfect); Hardware survives.
    let mixer_kind = if exclusive_mode {
        match (settings.mixer_type, settings.mixer_control.as_ref()) {
            (Some(MixerType::Hardware), Some(ctrl)) if !ctrl.is_empty() => {
                EffectiveMixer::Hardware(ctrl.as_str())
            }
            // Hardware requested but no control supplied — degrade
            // to None in bit-perfect (operator wanted hardware,
            // got no control; software-fallback is digital scaling
            // which violates bit-perfect, so the right thing in
            // bit-perfect is no mixer rather than silent
            // promotion to softvol).
            _ => EffectiveMixer::None,
        }
    } else {
        match (settings.mixer_type, settings.mixer_control.as_ref()) {
            (Some(MixerType::Hardware), Some(ctrl)) if !ctrl.is_empty() => {
                EffectiveMixer::Hardware(ctrl.as_str())
            }
            (Some(MixerType::Hardware), _) => {
                // Hardware requested but no control supplied —
                // degrade-to-software safety net. The renderer
                // surfaces this as Software here; the plugin's
                // `parse_mixer_config_from_settings_state` path
                // emits the operator-visible WARN on the same
                // condition.
                EffectiveMixer::Software
            }
            (Some(MixerType::Software), _) => EffectiveMixer::Software,
            (Some(MixerType::None) | None, _) => EffectiveMixer::None,
        }
    };

    // Hardware terminus — the named card the chain delivers to.
    let terminus_name = format!("{node_prefix}_terminus");
    let rate_name = format!("{node_prefix}_rate");
    let mixer_name = format!("{node_prefix}_mixer");

    writeln!(out, "pcm.{terminus_name} {{").unwrap();
    match output_device {
        Some(device) => {
            writeln!(out, "    type hw").unwrap();
            writeln!(out, "    card \"{}\"", parse_card_name(device)).unwrap();
            writeln!(out, "    device {}", parse_card_device(device)).unwrap();
        }
        None => {
            writeln!(out, "    type null").unwrap();
        }
    }
    writeln!(out, "}}").unwrap();
    out.push('\n');

    // Optional resampling node inserted between the front-end
    // `pcm.evo` and either the mixer or the terminus.
    if let Some(rate) = resampling_node {
        writeln!(out, "pcm.{rate_name} {{").unwrap();
        writeln!(out, "    type plug").unwrap();
        writeln!(out, "    slave {{").unwrap();
        writeln!(out, "        pcm \"{terminus_name}\"").unwrap();
        writeln!(out, "        rate {rate}").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        out.push('\n');
    }

    // Mixer node when software-mixing. Suppressed in bit-perfect
    // mode by the mixer_kind branch above (it cannot be
    // `Software` when `exclusive_mode = true`).
    if matches!(mixer_kind, EffectiveMixer::Software) {
        writeln!(out, "pcm.{mixer_name} {{").unwrap();
        writeln!(out, "    type softvol").unwrap();
        writeln!(
            out,
            "    slave.pcm \"{}\"",
            if resampling_node.is_some() {
                &rate_name
            } else {
                &terminus_name
            }
        )
        .unwrap();
        writeln!(out, "    control.name \"Evo Master\"").unwrap();
        writeln!(
            out,
            "    control.card \"{}\"",
            parse_card_name(operator_device)
        )
        .unwrap();
        writeln!(out, "}}").unwrap();
        out.push('\n');
    }

    // Front-end `pcm.evo` chain — what MPD / source plugins
    // write into. Two shapes:
    //
    //   - Default (operator-friendly): `type plug` for
    //     automatic format conversion; slave is the resolved
    //     downstream node (mixer / rate / terminus).
    //   - Bit-perfect (`exclusive_mode = true`): `type hw`
    //     directly, byte-identical path. No `plug` node, no
    //     in-chain format conversion. The DAC's open will fail
    //     if the source format does not match; that is the
    //     correct bit-perfect failure mode (operator-visible
    //     EBUSY / ENOTSUP), not silent format mangling.
    if exclusive_mode {
        writeln!(out, "pcm.{front_pcm_name} {{").unwrap();
        match output_device {
            Some(device) => {
                writeln!(out, "    type hw").unwrap();
                writeln!(out, "    card \"{}\"", parse_card_name(device))
                    .unwrap();
                writeln!(out, "    device {}", parse_card_device(device))
                    .unwrap();
            }
            None => {
                writeln!(out, "    type null").unwrap();
            }
        }
        writeln!(out, "    hint {{").unwrap();
        writeln!(out, "        show on").unwrap();
        writeln!(
            out,
            "        description \"evo modular pipeline (bit-perfect)\""
        )
        .unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        out.push('\n');
    } else {
        let slave_name = match (mixer_kind, resampling_node.is_some()) {
            (EffectiveMixer::Software, _) => mixer_name.as_str(),
            (_, true) => rate_name.as_str(),
            _ => terminus_name.as_str(),
        };
        writeln!(out, "pcm.{front_pcm_name} {{").unwrap();
        writeln!(out, "    type plug").unwrap();
        writeln!(out, "    slave.pcm \"{slave_name}\"").unwrap();
        writeln!(out, "    hint {{").unwrap();
        writeln!(out, "        show on").unwrap();
        writeln!(
            out,
            "        description \"evo modular pipeline (options-rendered)\""
        )
        .unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        out.push('\n');
    }

    // `ctl.evo` — operator-visible control surface. For hardware
    // mixers, binds to the named control on the card; for
    // software / none, binds to the card itself (volume is the
    // softvol node's control, or none).
    writeln!(out, "ctl.evo {{").unwrap();
    writeln!(out, "    type hw").unwrap();
    writeln!(out, "    card \"{}\"", parse_card_name(operator_device)).unwrap();
    if let EffectiveMixer::Hardware(ctrl) = mixer_kind {
        // ALSA's `ctl` type does not take a control name —
        // operator gestures pick the named control at runtime
        // via amixer. Render the chosen control name as a
        // comment-attached hint so operators / diagnostic
        // tools can read it without parsing the binding the
        // playback warden (mpd) holds.
        writeln!(out, "    # hardware-mixer control: \"{ctrl}\"").unwrap();
    }
    writeln!(out, "}}").unwrap();

    out
}

/// Extract an [`OptionsSettings`] from an
/// `audio.options.settings` subject-state payload. The payload
/// is the typed Settings struct the playback.options plugin
/// publishes, serialised through serde_json — the shape mirrors
/// `evo-catalogue-schemas/org.evoframework/audio/options.v1.toml`.
///
/// Missing / unparseable fields render as `None` rather than
/// returning a parse error: the renderer falls through to the
/// bootstrap baseline for each unset field, and operator-visible
/// configuration is an additive surface rather than a
/// validate-or-refuse contract. Plugins emitting malformed state
/// are surfaced through the framework's separate state-validation
/// path (the publisher contract), not through this consumer.
pub fn extract_options_settings_from_state(
    state: &serde_json::Value,
) -> OptionsSettings {
    let mixer_type = state
        .get("mixer_type")
        .and_then(|v| v.as_str())
        .map(str::to_ascii_lowercase)
        .and_then(|s| match s.as_str() {
            "none" => Some(MixerType::None),
            "software" => Some(MixerType::Software),
            "hardware" => Some(MixerType::Hardware),
            _ => None,
        });

    let mixer_control = state
        .get("mixer_control")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let output_device = state
        .get("output_device")
        .and_then(|v| {
            // Accept both the simple-string form (legacy /
            // future) and the typed structured form the
            // playback.options Settings carries via the
            // OutputDevice variant. The structured form
            // serialises as an object with a `pcm` field
            // naming the ALSA descriptor.
            v.as_str().map(str::to_string).or_else(|| {
                v.get("pcm").and_then(|p| p.as_str()).map(str::to_string)
            })
        })
        .filter(|s| !s.is_empty());

    // The subject state may carry an absent field (operator
    // never touched it) or an object with `enabled` and a
    // target rate. The rate is `target_rate_hz` (a number) or
    // `target_samplerate`, the key playback.options publishes,
    // as a string of digits (empty while the policy is unset).
    // Reading only the first left every resampling gesture
    // unrendered.
    let resampling = state.get("resampling").and_then(|r| {
        let enabled = r.get("enabled").and_then(|v| v.as_bool())?;
        let target_rate_hz = r
            .get("target_rate_hz")
            .and_then(|v| v.as_u64())
            .or_else(|| {
                let v = r.get("target_samplerate")?;
                v.as_u64()
                    .or_else(|| v.as_str()?.trim().parse::<u64>().ok())
            })
            .and_then(|hz| u32::try_from(hz).ok())?;
        Some(Resampling {
            enabled,
            target_rate_hz,
        })
    });

    let exclusive_mode = state.get("exclusive_mode").and_then(|v| v.as_bool());

    OptionsSettings {
        mixer_type,
        mixer_control,
        output_device,
        resampling,
        exclusive_mode,
    }
}

/// Atomically write `body` to `path` via the tempfile-rename
/// pattern. The temp file is created in the same parent
/// directory as `path` so `rename(2)` is a same-filesystem
/// atomic operation. On success the operator-visible drop-in
/// transitions from old contents to new contents in one
/// kernel-level step; partial writes cannot leak through.
///
/// Fails with `io::Error` when the parent directory is missing,
/// not writable by the steward's service user, or the rename
/// fails. The caller logs the failure at warn level (recoverable;
/// the previous drop-in remains on disk).
/// Would writing `body` to `path` change anything?
///
/// The drop-in was rewritten on every settings update, whether
/// or not the rendered bytes differed, and each rewrite is an
/// operator-visible "pipeline definition changed" happening plus
/// a reason for downstream consumers to re-read. An options
/// change that does not touch this file should not look like one
/// that does.
///
/// `Ok(true)` means the bytes differ, or there is no file yet,
/// and the write should proceed. `Err` is returned for a read
/// that failed for any other reason: without the current bytes
/// there is no evidence a rewrite is needed, and the caller
/// decides what to do rather than being told "unchanged" or
/// "changed" on no evidence.
pub async fn drop_in_needs_rewrite(
    path: &Path,
    body: &str,
) -> io::Result<bool> {
    match tokio::fs::read_to_string(path).await {
        Ok(existing) => Ok(existing != body),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

pub async fn atomic_write_drop_in(path: &Path, body: &str) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::other(format!(
            "drop-in path {} has no parent directory",
            path.display()
        ))
    })?;
    // The temp filename carries the canonical drop-in basename
    // + a `.tmp` suffix so any interrupted write that survives
    // the rename window is discoverable + cleanable through
    // ordinary `ls`.
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::other(format!(
            "drop-in path {} has no file name",
            path.display()
        ))
    })?;
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = parent.join(&tmp_name);

    // Write the temp file. tokio::fs::write replaces if the
    // file exists; this gives us idempotent retry on interrupted
    // prior writes.
    tokio::fs::write(&tmp_path, body.as_bytes()).await?;
    // Rename is atomic on POSIX same-filesystem.
    tokio::fs::rename(&tmp_path, path).await?;
    Ok(())
}

/// Internal enum the renderer consults after collapsing the
/// hardware-without-control degrade case to Software.
#[derive(Debug, Clone, Copy)]
enum EffectiveMixer<'a> {
    None,
    Software,
    Hardware(&'a str),
}

/// Extract the card name from an `hw:CARD=NAME,DEV=N` or
/// `hw:N,M` descriptor. Returns the verbatim card token; the
/// renderer quotes it as a string in the asound.conf output.
pub(crate) fn parse_card_name(descriptor: &str) -> &str {
    if let Some(rest) = descriptor.strip_prefix("hw:CARD=") {
        // hw:CARD=DAC,DEV=0 → DAC
        rest.split(',').next().unwrap_or(rest)
    } else if let Some(rest) = descriptor.strip_prefix("hw:") {
        // hw:2,0 → 2
        rest.split(',').next().unwrap_or(rest)
    } else {
        descriptor
    }
}

/// Extract the device index from a descriptor; defaults to `0`
/// when not present (matches alsa convention).
pub(crate) fn parse_card_device(descriptor: &str) -> u32 {
    let after_card = if let Some(rest) = descriptor.strip_prefix("hw:CARD=") {
        rest
    } else if let Some(rest) = descriptor.strip_prefix("hw:") {
        rest
    } else {
        return 0;
    };
    after_card
        .split(',')
        .nth(1)
        .and_then(|s| {
            s.strip_prefix("DEV=")
                .unwrap_or(s)
                .trim()
                .parse::<u32>()
                .ok()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {

    /// The drop-in is rewritten only when the bytes changed.
    ///
    /// It was rewritten on every settings update, and each
    /// rewrite is an operator-visible "the pipeline definition
    /// changed" happening plus a reason for consumers to re-read.
    /// An options change that does not touch this file must not
    /// look like one that does.
    #[tokio::test]
    async fn a_drop_in_is_rewritten_only_when_the_bytes_changed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("evo-options.conf");

        // Absent: there is nothing to compare against, so write.
        assert!(
            drop_in_needs_rewrite(&path, "body\n").await.unwrap(),
            "an absent drop-in must be written"
        );

        tokio::fs::write(&path, "body\n").await.unwrap();
        assert!(
            !drop_in_needs_rewrite(&path, "body\n").await.unwrap(),
            "identical bytes must not be rewritten"
        );
        assert!(
            drop_in_needs_rewrite(&path, "other\n").await.unwrap(),
            "changed bytes must be rewritten"
        );
    }

    /// A drop-in that cannot be read leaves the file alone.
    ///
    /// Without the current bytes there is no evidence a rewrite is
    /// needed, and the caller must not be told "changed" on no
    /// evidence — that is how a transient read error becomes a
    /// rewrite and a happening on every update.
    #[tokio::test]
    async fn an_unreadable_drop_in_is_an_error_not_a_rewrite() {
        let dir = tempfile::tempdir().expect("temp dir");
        // A directory where a file is expected: the read fails
        // with something other than NotFound.
        let path = dir.path().join("evo-options.conf");
        tokio::fs::create_dir(&path).await.unwrap();

        let got = drop_in_needs_rewrite(&path, "body\n").await;
        assert!(
            got.is_err(),
            "an unreadable drop-in must not answer 'rewrite': {got:?}"
        );
    }
    use super::*;

    #[test]
    fn default_settings_render_baseline_chain() {
        let s = OptionsSettings::default();
        let out = render_drop_in(&s);
        assert!(out.contains("pcm.evo {"));
        assert!(out.contains("type plug"));
        assert!(out.contains("slave.pcm \"evo_terminus\""));
        assert!(out.contains("card \"DAC\""));
        assert!(out.contains("device 0"));
        // No mixer, no resampling.
        assert!(!out.contains("type softvol"));
        assert!(!out.contains("evo_rate"));
        assert!(!out.contains("evo_mixer"));
    }

    #[test]
    fn software_mixer_inserts_softvol_node() {
        let s = OptionsSettings {
            mixer_type: Some(MixerType::Software),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        assert!(out.contains("pcm.evo_mixer {"));
        assert!(out.contains("type softvol"));
        assert!(out.contains("slave.pcm \"evo_terminus\""));
        assert!(out.contains("control.name \"Evo Master\""));
        // Front-end chains through the mixer.
        let evo_block = out
            .split("pcm.evo {")
            .nth(1)
            .expect("pcm.evo block present");
        assert!(evo_block.contains("slave.pcm \"evo_mixer\""));
    }

    #[test]
    fn hardware_mixer_with_control_skips_softvol() {
        let s = OptionsSettings {
            mixer_type: Some(MixerType::Hardware),
            mixer_control: Some("Digital".to_string()),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        assert!(!out.contains("type softvol"));
        assert!(!out.contains("evo_mixer"));
        // Hardware-mixer control surfaces as a comment hint on ctl.evo.
        assert!(out.contains("# hardware-mixer control: \"Digital\""));
        let evo_block = out
            .split("pcm.evo {")
            .nth(1)
            .expect("pcm.evo block present");
        assert!(evo_block.contains("slave.pcm \"evo_terminus\""));
    }

    #[test]
    fn hardware_without_control_degrades_to_software() {
        let s = OptionsSettings {
            mixer_type: Some(MixerType::Hardware),
            mixer_control: None,
            ..Default::default()
        };
        let out = render_drop_in(&s);
        // Degrade safety net: hardware without control falls back
        // to software-mixer rendering.
        assert!(out.contains("type softvol"));
        assert!(out.contains("pcm.evo_mixer"));
    }

    #[test]
    fn resampling_inserts_rate_node_between_front_end_and_terminus() {
        let s = OptionsSettings {
            resampling: Some(Resampling {
                enabled: true,
                target_rate_hz: 96000,
            }),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        assert!(out.contains("pcm.evo_rate {"));
        assert!(out.contains("rate 96000"));
        let rate_block = out
            .split("pcm.evo_rate {")
            .nth(1)
            .expect("pcm.evo_rate block present");
        assert!(rate_block.contains("pcm \"evo_terminus\""));
        let evo_block = out
            .split("pcm.evo {")
            .nth(1)
            .expect("pcm.evo block present");
        assert!(evo_block.contains("slave.pcm \"evo_rate\""));
    }

    #[test]
    fn resampling_with_software_mixer_chains_rate_then_mixer() {
        let s = OptionsSettings {
            mixer_type: Some(MixerType::Software),
            resampling: Some(Resampling {
                enabled: true,
                target_rate_hz: 192000,
            }),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        assert!(out.contains("rate 192000"));
        assert!(out.contains("pcm.evo_mixer"));
        // Mixer chains through the rate node.
        let mixer_block = out
            .split("pcm.evo_mixer {")
            .nth(1)
            .expect("pcm.evo_mixer block present");
        assert!(mixer_block.contains("slave.pcm \"evo_rate\""));
        let evo_block = out
            .split("pcm.evo {")
            .nth(1)
            .expect("pcm.evo block present");
        assert!(evo_block.contains("slave.pcm \"evo_mixer\""));
    }

    #[test]
    fn explicit_output_device_overrides_default() {
        let s = OptionsSettings {
            output_device: Some("hw:CARD=USBDAC,DEV=0".to_string()),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        assert!(out.contains("card \"USBDAC\""));
        assert!(!out.contains("card \"DAC\""));
    }

    #[test]
    fn output_device_with_explicit_dev_index_renders_correctly() {
        let s = OptionsSettings {
            output_device: Some("hw:CARD=MultiDevice,DEV=2".to_string()),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        assert!(out.contains("card \"MultiDevice\""));
        assert!(out.contains("device 2"));
    }

    #[test]
    fn empty_output_device_falls_through_to_default() {
        let s = OptionsSettings {
            output_device: Some(String::new()),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        assert!(out.contains("card \"DAC\""));
    }

    /// The reference `asound.conf` body the bootstrap renders for a
    /// host whose card is `card`.
    fn baseline_conf(card: &str) -> String {
        format!(
            "pcm.evo {{\n    type plug\n    slave.pcm \"evo_dac\"\n    hint {{\n        show on\n    }}\n}}\n\
             pcm.evo_dac {{\n    type hw\n    card \"{card}\"\n    device 0\n}}\n\
             ctl.evo {{\n    type hw\n    card \"{card}\"\n}}\n"
        )
    }

    #[test]
    fn the_baseline_device_is_the_card_the_bootstrap_wrote() {
        assert_eq!(
            baseline_output_device(&baseline_conf("I82801AAICH")).as_deref(),
            Some("hw:CARD=I82801AAICH,DEV=0")
        );
        assert_eq!(
            baseline_output_device(&baseline_conf("DAC")).as_deref(),
            Some("hw:CARD=DAC,DEV=0")
        );
    }

    #[test]
    fn the_baseline_device_reads_the_card_and_device_of_that_block_only() {
        // `pcm.evo_terminus_tap` names Loopback and the ctl names
        // its own card; neither is the chain's terminus.
        let body = "\
pcm.evo_terminus_tap {\n    type hw\n    card \"Loopback\"\n    device 0\n    subdevice 7\n}\n\
# pcm.evo_dac { type hw card \"Commented\" }\n\
pcm.evo_dac {\n    type hw\n    card USB   # a bare word\n    device 2\n}\n\
ctl.evo {\n    type hw\n    card \"Other\"\n}\n";
        assert_eq!(
            baseline_output_device(body).as_deref(),
            Some("hw:CARD=USB,DEV=2")
        );
    }

    #[test]
    fn a_card_index_is_the_hw_n_m_form() {
        let body =
            "pcm.evo_dac {\n    type hw\n    card \"3\"\n    device 0\n}\n";
        assert_eq!(baseline_output_device(body).as_deref(), Some("hw:3,0"));
    }

    #[test]
    fn a_baseline_that_names_no_usable_card_is_none() {
        // No block, a block that is not hardware, no card, and the
        // template's own unsubstituted placeholder.
        assert_eq!(baseline_output_device(""), None);
        assert_eq!(
            baseline_output_device("pcm.evo {\n    type plug\n}\n"),
            None
        );
        assert_eq!(
            baseline_output_device(
                "pcm.evo_dac {\n    type null\n    card \"X\"\n}\n"
            ),
            None
        );
        assert_eq!(
            baseline_output_device("pcm.evo_dac {\n    type hw\n}\n"),
            None
        );
        assert_eq!(
            baseline_output_device(&baseline_conf("@EVO_AUDIO_CARD@")),
            None
        );
    }

    #[test]
    fn the_reference_template_names_the_card_it_is_given() {
        let template = include_str!("../../../dist/alsa/asound.conf");
        let rendered = template.replace("@EVO_AUDIO_CARD@", "I82801AAICH");
        assert_eq!(
            baseline_output_device(&rendered).as_deref(),
            Some("hw:CARD=I82801AAICH,DEV=0")
        );
        // Unrendered, it names nothing a host could open.
        assert_eq!(baseline_output_device(template), None);
    }

    #[test]
    fn an_operators_choice_is_never_replaced_by_the_baseline() {
        let chosen = OptionsSettings {
            output_device: Some("hw:CARD=USBDAC,DEV=0".to_string()),
            ..Default::default()
        };
        assert_eq!(
            with_baseline_device(chosen, "hw:CARD=I82801AAICH,DEV=0")
                .output_device
                .as_deref(),
            Some("hw:CARD=USBDAC,DEV=0")
        );
        for empty in [None, Some(String::new())] {
            let unset = OptionsSettings {
                output_device: empty,
                ..Default::default()
            };
            assert_eq!(
                with_baseline_device(unset, "hw:CARD=I82801AAICH,DEV=0")
                    .output_device
                    .as_deref(),
                Some("hw:CARD=I82801AAICH,DEV=0")
            );
        }
    }

    #[test]
    fn render_is_deterministic() {
        let s = OptionsSettings {
            mixer_type: Some(MixerType::Software),
            resampling: Some(Resampling {
                enabled: true,
                target_rate_hz: 96000,
            }),
            output_device: Some("hw:CARD=DAC,DEV=0".to_string()),
            ..Default::default()
        };
        let first = render_drop_in(&s);
        let second = render_drop_in(&s);
        assert_eq!(
            first, second,
            "renderer must produce byte-identical output for identical input"
        );
    }

    #[test]
    fn render_ends_with_single_trailing_newline() {
        let s = OptionsSettings::default();
        let out = render_drop_in(&s);
        assert!(out.ends_with('\n'));
        assert!(!out.ends_with("\n\n"));
    }

    #[test]
    fn render_carries_do_not_edit_header_comment() {
        let s = OptionsSettings::default();
        let out = render_drop_in(&s);
        assert!(out.contains("# Auto-generated"));
        assert!(out.contains("DO NOT EDIT BY HAND"));
        assert!(out.contains("org.evoframework.delivery.alsa"));
    }

    // ---- extractor coverage ----

    #[test]
    fn extractor_returns_default_for_empty_state() {
        let s = extract_options_settings_from_state(&serde_json::json!({}));
        assert_eq!(s, OptionsSettings::default());
    }

    #[test]
    fn extractor_parses_software_mixer_type() {
        let s = extract_options_settings_from_state(
            &serde_json::json!({"mixer_type": "software"}),
        );
        assert_eq!(s.mixer_type, Some(MixerType::Software));
    }

    #[test]
    fn extractor_parses_hardware_mixer_with_control() {
        let s = extract_options_settings_from_state(
            &serde_json::json!({"mixer_type": "hardware", "mixer_control": "Digital"}),
        );
        assert_eq!(s.mixer_type, Some(MixerType::Hardware));
        assert_eq!(s.mixer_control.as_deref(), Some("Digital"));
    }

    #[test]
    fn extractor_accepts_simple_string_output_device() {
        let s = extract_options_settings_from_state(&serde_json::json!({
            "output_device": "hw:CARD=USBDAC,DEV=0"
        }));
        assert_eq!(s.output_device.as_deref(), Some("hw:CARD=USBDAC,DEV=0"));
    }

    #[test]
    fn extractor_accepts_structured_output_device_via_pcm_field() {
        let s = extract_options_settings_from_state(&serde_json::json!({
            "output_device": {"pcm": "hw:CARD=DAC,DEV=0"}
        }));
        assert_eq!(s.output_device.as_deref(), Some("hw:CARD=DAC,DEV=0"));
    }

    #[test]
    fn extractor_parses_resampling_node() {
        let s = extract_options_settings_from_state(&serde_json::json!({
            "resampling": {"enabled": true, "target_rate_hz": 96000}
        }));
        assert_eq!(
            s.resampling,
            Some(Resampling {
                enabled: true,
                target_rate_hz: 96000
            })
        );
    }

    /// playback.options publishes the rate as `target_samplerate`,
    /// a string of digits, and empty while the policy is unset.
    #[test]
    fn extractor_reads_the_rate_playback_options_publishes() {
        let on = extract_options_settings_from_state(&serde_json::json!({
            "resampling": {
                "enabled": true,
                "target_bitdepth": "24",
                "target_samplerate": "48000",
                "quality": "medium"
            }
        }));
        assert_eq!(
            on.resampling,
            Some(Resampling {
                enabled: true,
                target_rate_hz: 48000
            })
        );
        let unset = extract_options_settings_from_state(&serde_json::json!({
            "resampling": {
                "enabled": false,
                "target_bitdepth": "",
                "target_samplerate": "",
                "quality": ""
            }
        }));
        assert_eq!(unset.resampling, None);
        let junk = extract_options_settings_from_state(&serde_json::json!({
            "resampling": {"enabled": true, "target_samplerate": "fast"}
        }));
        assert_eq!(junk.resampling, None);
    }

    #[test]
    fn extractor_ignores_unknown_mixer_type_string() {
        let s = extract_options_settings_from_state(&serde_json::json!({
            "mixer_type": "magic"
        }));
        assert_eq!(s.mixer_type, None);
    }

    #[test]
    fn extractor_full_round_trip_renders_expected_pipeline() {
        let s = extract_options_settings_from_state(&serde_json::json!({
            "mixer_type": "software",
            "output_device": "hw:CARD=DAC,DEV=0",
            "resampling": {"enabled": true, "target_rate_hz": 192000}
        }));
        let out = render_drop_in(&s);
        assert!(out.contains("type softvol"));
        assert!(out.contains("rate 192000"));
        assert!(out.contains("card \"DAC\""));
    }

    // ---- bit-perfect (exclusive_mode) coverage ----

    #[test]
    fn extractor_parses_exclusive_mode_true() {
        let s = extract_options_settings_from_state(
            &serde_json::json!({"exclusive_mode": true}),
        );
        assert_eq!(s.exclusive_mode, Some(true));
    }

    #[test]
    fn extractor_parses_exclusive_mode_false() {
        let s = extract_options_settings_from_state(
            &serde_json::json!({"exclusive_mode": false}),
        );
        assert_eq!(s.exclusive_mode, Some(false));
    }

    #[test]
    fn extractor_treats_missing_exclusive_mode_as_unset() {
        let s = extract_options_settings_from_state(&serde_json::json!({}));
        assert_eq!(s.exclusive_mode, None);
    }

    #[test]
    fn bit_perfect_renders_pcm_evo_as_direct_hw_no_plug_front_end() {
        let s = OptionsSettings {
            exclusive_mode: Some(true),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        // The front-end pcm.evo block must be `type hw` directly.
        let evo_block = out
            .split("pcm.evo {")
            .nth(1)
            .expect("pcm.evo block present");
        let block_end = evo_block.find('}').expect("pcm.evo block terminator");
        let pcm_evo_body = &evo_block[..block_end];
        assert!(
            pcm_evo_body.contains("type hw"),
            "bit-perfect front-end must be `type hw` (no plug); \
             pcm.evo block was: {pcm_evo_body}"
        );
        assert!(
            !pcm_evo_body.contains("type plug"),
            "bit-perfect front-end must NOT contain `type plug` \
             (that's the conversion path); pcm.evo block was: \
             {pcm_evo_body}"
        );
        // Hint description must reflect the bit-perfect branch.
        assert!(
            pcm_evo_body.contains("bit-perfect"),
            "bit-perfect hint description missing"
        );
    }

    #[test]
    fn bit_perfect_suppresses_resampling_node_even_when_requested() {
        let s = OptionsSettings {
            exclusive_mode: Some(true),
            resampling: Some(Resampling {
                enabled: true,
                target_rate_hz: 192000,
            }),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        assert!(
            !out.contains("evo_rate"),
            "bit-perfect must suppress the resampling node — \
             rate conversion is a `plug` operation that violates \
             bit-perfect; render: {out}"
        );
        assert!(
            !out.contains("rate 192000"),
            "bit-perfect must not carry the requested rate as a \
             conversion target; render: {out}"
        );
    }

    #[test]
    fn bit_perfect_suppresses_software_mixer_node_even_when_requested() {
        let s = OptionsSettings {
            exclusive_mode: Some(true),
            mixer_type: Some(MixerType::Software),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        assert!(
            !out.contains("type softvol"),
            "bit-perfect must suppress softvol — digital scaling \
             is not bit-perfect; render: {out}"
        );
        assert!(
            !out.contains("evo_mixer"),
            "bit-perfect must suppress the evo_mixer node — \
             softvol is the only thing it carries; render: {out}"
        );
    }

    #[test]
    fn bit_perfect_keeps_hardware_mixer_for_ctl_evo_binding() {
        // Hardware mixer attaches at ctl.evo (analog / transparent
        // path); bit-perfect tolerates it.
        let s = OptionsSettings {
            exclusive_mode: Some(true),
            mixer_type: Some(MixerType::Hardware),
            mixer_control: Some("Digital".to_string()),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        // pcm.evo is still direct hw (no plug); ctl.evo still
        // binds the hardware control.
        let evo_block = out
            .split("pcm.evo {")
            .nth(1)
            .expect("pcm.evo block present");
        let block_end = evo_block.find('}').expect("pcm.evo block terminator");
        let pcm_evo_body = &evo_block[..block_end];
        assert!(pcm_evo_body.contains("type hw"));
        assert!(!pcm_evo_body.contains("type plug"));
        assert!(
            out.contains("ctl.evo"),
            "ctl.evo binding stays for hardware-mixer control"
        );
    }

    #[test]
    fn default_path_still_renders_with_plug_when_exclusive_off() {
        let s = OptionsSettings {
            exclusive_mode: Some(false),
            ..Default::default()
        };
        let out = render_drop_in(&s);
        let evo_block = out
            .split("pcm.evo {")
            .nth(1)
            .expect("pcm.evo block present");
        let block_end = evo_block.find('}').expect("pcm.evo block terminator");
        let pcm_evo_body = &evo_block[..block_end];
        assert!(
            pcm_evo_body.contains("type plug"),
            "non-bit-perfect default must keep the `plug` \
             front-end so any source format opens cleanly"
        );
    }

    #[test]
    fn bit_perfect_render_is_deterministic() {
        let s = OptionsSettings {
            exclusive_mode: Some(true),
            output_device: Some("hw:CARD=USBDAC,DEV=0".to_string()),
            ..Default::default()
        };
        let first = render_drop_in(&s);
        let second = render_drop_in(&s);
        assert_eq!(
            first, second,
            "bit-perfect render must be byte-identical for identical inputs"
        );
    }

    #[test]
    fn source_local_target_renders_evo_local_frontend_not_evo() {
        let s = OptionsSettings {
            mixer_type: Some(MixerType::Software),
            output_device: Some("hw:CARD=DAC,DEV=0".to_string()),
            ..Default::default()
        };
        let out = render_drop_in_for_target(&s, RenderTarget::SourceLocal);
        assert!(out.contains("pcm.evo_local {"));
        assert!(!out.contains("pcm.evo {\n"));
        assert!(out.contains("pcm.evo_local_mixer {"));
        assert!(out.contains("pcm.evo_local_terminus {"));
    }

    #[test]
    fn source_local_target_bit_perfect_keeps_evo_local_direct_hw() {
        let s = OptionsSettings {
            exclusive_mode: Some(true),
            output_device: Some("hw:CARD=USBDAC,DEV=0".to_string()),
            ..Default::default()
        };
        let out = render_drop_in_for_target(&s, RenderTarget::SourceLocal);
        let block = out
            .split("pcm.evo_local {")
            .nth(1)
            .expect("evo_local block present");
        let end = block.find('}').expect("evo_local block end");
        let body = &block[..end];
        assert!(body.contains("type hw"));
        assert!(!body.contains("type plug"));
    }

    // ---- atomic-write coverage ----

    #[tokio::test]
    async fn atomic_write_creates_file_with_expected_contents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("evo-options.conf");
        let body = "pcm.evo_test { type plug }\n";
        atomic_write_drop_in(&path, body).await.expect("write");
        let read_back =
            tokio::fs::read_to_string(&path).await.expect("read back");
        assert_eq!(read_back, body);
    }

    #[tokio::test]
    async fn atomic_write_replaces_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("evo-options.conf");
        tokio::fs::write(&path, "old contents").await.expect("seed");
        atomic_write_drop_in(&path, "new contents")
            .await
            .expect("rewrite");
        let read_back =
            tokio::fs::read_to_string(&path).await.expect("read back");
        assert_eq!(read_back, "new contents");
    }

    #[tokio::test]
    async fn atomic_write_leaves_no_stale_tmp_after_success() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("evo-options.conf");
        atomic_write_drop_in(&path, "x").await.expect("write");
        let tmp = path.with_file_name("evo-options.conf.tmp");
        assert!(!tmp.exists(), "tmp file must not survive the rename");
    }

    #[tokio::test]
    async fn atomic_write_refuses_path_without_parent() {
        let err = atomic_write_drop_in(Path::new("/"), "body")
            .await
            .expect_err("root path has no parent");
        let _ = err; // exact ErrorKind varies by OS; surface-shape only.
    }

    // ----- output binding -----

    /// `Follow` renders exactly the binding-free shape.
    #[test]
    fn follow_renders_what_the_settings_say() {
        let s = OptionsSettings {
            mixer_type: Some(MixerType::Software),
            output_device: Some("hw:CARD=DAC,DEV=0".to_string()),
            ..Default::default()
        };
        assert_eq!(
            render_drop_in_bound(
                &s,
                RenderTarget::Main,
                &OutputBinding::Follow
            ),
            render_drop_in(&s)
        );
    }

    /// A bound output is the terminus; the operator's card keeps
    /// the control surface and the softvol control.
    #[test]
    fn a_bound_output_is_the_terminus_and_the_operators_card_keeps_the_controls(
    ) {
        let s = OptionsSettings {
            mixer_type: Some(MixerType::Software),
            output_device: Some("hw:CARD=DAC,DEV=0".to_string()),
            ..Default::default()
        };
        let out = render_drop_in_bound(
            &s,
            RenderTarget::Main,
            &OutputBinding::Output("hw:1,0".to_string()),
        );
        assert!(out.contains("pcm.evo_terminus {\n    type hw\n    card \"1\"\n    device 0\n}"), "{out}");
        assert!(out.contains("control.card \"DAC\""), "{out}");
        assert!(
            out.contains("ctl.evo {\n    type hw\n    card \"DAC\""),
            "{out}"
        );
    }

    /// `Silent` renders a null terminus and nothing else moves.
    #[test]
    fn silent_renders_a_null_terminus() {
        let s = OptionsSettings {
            mixer_type: Some(MixerType::Hardware),
            mixer_control: Some("Digital".to_string()),
            output_device: Some("hw:CARD=DAC,DEV=0".to_string()),
            ..Default::default()
        };
        let out = render_drop_in_bound(
            &s,
            RenderTarget::Main,
            &OutputBinding::Silent,
        );
        assert!(
            out.contains("pcm.evo_terminus {\n    type null\n}"),
            "{out}"
        );
        assert!(out.contains("slave.pcm \"evo_terminus\""), "{out}");
        assert!(out.contains("ctl.evo {\n    type hw\n    card \"DAC\"\n    # hardware-mixer control: \"Digital\""), "{out}");

        // Bit-perfect has no terminus node: the front PCM is null.
        let exclusive = OptionsSettings {
            exclusive_mode: Some(true),
            ..s
        };
        let out = render_drop_in_bound(
            &exclusive,
            RenderTarget::Main,
            &OutputBinding::Silent,
        );
        assert!(out.contains("pcm.evo {\n    type null\n"), "{out}");
        assert!(!out.contains("card \"DAC\"\n    device"), "{out}");
    }
}
