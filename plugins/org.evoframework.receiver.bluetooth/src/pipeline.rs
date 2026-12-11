// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! From the packets of a stream to the player's own format: stereo, 16-bit,
//! 44.1 kHz.
//!
//! A packet is read ([`crate::rtp`]), its SBC frames are decoded
//! ([`evo_sbc`]), a mono stream is made stereo, and a 48 kHz stream is
//! converted ([`crate::resample`]). What goes missing is replaced by silence
//! of the same length, never by what came before, so a lost packet costs a
//! moment of quiet and the stream stays in step with the clock the source
//! keeps. A source that is not 44.1 or 48 kHz is refused.

use evo_sbc::{Decoder, FrameHeader};

use crate::resample::{Resampler, INPUT_RATE, OUTPUT_RATE};
use crate::rtp::{Depacketizer, RtpError};

/// The most samples per channel an SBC frame decodes to.
const MAX_FRAME_SAMPLES: usize = 128;

/// What the pipeline has seen, for the log and the operator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineStats {
    /// Packets that gave frames.
    pub packets: u64,
    /// Frames decoded.
    pub frames: u64,
    /// Packets that were not good packets (short, old, split, nonsense).
    pub bad_packets: u64,
    /// Frames that were not good frames (damaged, cut off).
    pub bad_frames: u64,
    /// Packets that never arrived.
    pub lost_packets: u64,
    /// Times the run was taken as restarted after a long silence.
    pub restarts: u64,
    /// Samples per channel of silence put where audio went missing, at the
    /// source rate.
    pub concealed: u64,
    /// The source's sampling rate, once known.
    pub rate: Option<u32>,
    /// The longest the source went without a packet, in milliseconds (the
    /// first packet is not counted: it only says how long the start took).
    /// Set by whatever reads the link, which is what knows the time.
    pub max_gap_ms: u64,
}

/// The pipeline refused the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PipelineError {
    /// The source chose a rate the sink does not serve.
    #[error("the source streams at {0} Hz, which this sink does not serve")]
    UnsupportedRate(u32),
}

/// Say, now and then, that a packet was not a good one: the first few, and
/// then each time the count doubles, so a stream of bad packets is one line
/// in the log and not thousands.
fn note_bad_packet(packet: &[u8], why: RtpError, count: u64) {
    if count <= 3 || count.is_power_of_two() {
        let seq = packet
            .get(2..4)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
            .unwrap_or(0);
        tracing::debug!(seq, ?why, bad_so_far = count, "a packet was dropped");
    }
}

/// One stream's way from packets to PCM.
pub struct Pipeline {
    decoder: Decoder,
    depack: Depacketizer,
    resampler: Resampler,
    rate: Option<u32>,
    /// Samples per channel the last good packet held, to size a gap.
    last_packet_samples: usize,
    stats: PipelineStats,
}

impl Default for Pipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl Pipeline {
    /// A pipeline at the start of a stream.
    pub fn new() -> Self {
        Self {
            decoder: Decoder::new(),
            depack: Depacketizer::new(),
            resampler: Resampler::new(),
            rate: None,
            last_packet_samples: 0,
            stats: PipelineStats::default(),
        }
    }

    /// What has been seen so far.
    pub fn stats(&self) -> &PipelineStats {
        &self.stats
    }

    /// Take one packet off the link; append the stereo 44.1 kHz audio it
    /// stands for (and for what went missing before it) to `out`.
    pub fn push(
        &mut self,
        packet: &[u8],
        out: &mut Vec<i16>,
    ) -> Result<(), PipelineError> {
        let parsed = match self.depack.parse(packet) {
            Ok(p) => p,
            Err(e) => {
                self.stats.bad_packets += 1;
                note_bad_packet(packet, e, self.stats.bad_packets);
                return Ok(());
            }
        };
        if parsed.restarted {
            tracing::debug!(
                seq = parsed.seq,
                "the stream's numbering restarted"
            );
            self.stats.restarts += 1;
            self.decoder.reset();
            self.resampler.reset();
        } else if parsed.lost > 0 {
            tracing::debug!(
                seq = parsed.seq,
                missing = parsed.lost,
                "packets missing from the stream"
            );
            self.stats.lost_packets += u64::from(parsed.lost);
            // sized from the last packet that held audio; with none yet there
            // is nothing to size it by and nothing is made up
            let gap = usize::from(parsed.lost) * self.last_packet_samples;
            if gap > 0 {
                self.silence(gap, out);
            }
        }

        let mut block: Vec<i16> = Vec::with_capacity(
            usize::from(parsed.count) * MAX_FRAME_SAMPLES * 2,
        );
        let mut rest = parsed.frames;
        let mut samples_in_packet = 0usize;
        let mut pcm = [0i16; 2 * MAX_FRAME_SAMPLES];
        while !rest.is_empty() {
            let Ok(header) = FrameHeader::parse(rest) else {
                self.stats.bad_frames += 1;
                break;
            };
            let hz = header.frequency.hz();
            if hz != OUTPUT_RATE && hz != INPUT_RATE {
                return Err(PipelineError::UnsupportedRate(hz));
            }
            if self.rate != Some(hz) {
                // a first frame, or a source that changed its mind: a new
                // configuration is a new stream, with nothing carried over
                self.decoder.reset();
                self.resampler.reset();
                self.rate = Some(hz);
                self.stats.rate = Some(hz);
            }
            let len = header.frame_len().min(rest.len());
            match self.decoder.decode(&rest[..len], &mut pcm) {
                Ok(done) => {
                    self.stats.frames += 1;
                    samples_in_packet += done.samples_per_channel;
                    let n = done.samples_per_channel * done.channels;
                    if done.channels == 1 {
                        for &s in &pcm[..n] {
                            block.push(s);
                            block.push(s);
                        }
                    } else {
                        block.extend_from_slice(&pcm[..n]);
                    }
                }
                Err(_) => {
                    // a damaged frame is its own length of quiet
                    self.stats.bad_frames += 1;
                    let quiet = header.samples_per_channel();
                    samples_in_packet += quiet;
                    block.extend(std::iter::repeat_n(0i16, quiet * 2));
                    self.stats.concealed += quiet as u64;
                }
            }
            rest = &rest[len..];
        }
        self.stats.packets += 1;
        if samples_in_packet > 0 {
            self.last_packet_samples = samples_in_packet;
        }
        self.emit(&block, out);
        Ok(())
    }

    /// Put `samples` per channel of silence at the source rate into `out`.
    fn silence(&mut self, samples: usize, out: &mut Vec<i16>) {
        self.stats.concealed += samples as u64;
        let block = vec![0i16; samples * 2];
        self.emit(&block, out);
    }

    /// Hand a block of stereo audio at the source rate on at the player's.
    fn emit(&mut self, block: &[i16], out: &mut Vec<i16>) {
        match self.rate {
            Some(INPUT_RATE) => self.resampler.process(block, out),
            _ => out.extend_from_slice(block),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdata::*;

    fn run(p: &mut Pipeline, packets: &[Vec<u8>]) -> Vec<i16> {
        let mut out = Vec::new();
        for pk in packets {
            p.push(pk, &mut out).unwrap();
        }
        out
    }

    #[test]
    fn a_44_1_khz_stream_comes_out_exactly_as_the_reference_decoded_it() {
        let (frames, expected) = vector(XQ_44K);
        let mut p = Pipeline::new();
        let out = run(&mut p, &packets(&split(&frames), 3, 100));
        assert_eq!(out, expected, "no conversion, no change");
        assert_eq!(p.stats().rate, Some(44_100));
        assert_eq!(p.stats().frames, 24);
        assert_eq!(
            (
                p.stats().bad_packets,
                p.stats().bad_frames,
                p.stats().lost_packets
            ),
            (0, 0, 0)
        );
    }

    #[test]
    fn packet_size_does_not_change_the_audio() {
        let (frames, _) = vector(XQ_44K);
        let all = split(&frames);
        let whole = run(&mut Pipeline::new(), &packets(&all, 1, 0));
        for per in [2usize, 5, 24] {
            assert_eq!(
                run(&mut Pipeline::new(), &packets(&all, per, 0)),
                whole,
                "{per} frames a packet"
            );
        }
    }

    #[test]
    fn a_mono_stream_is_made_stereo() {
        let (frames, expected) = vector(MONO_44K);
        let out = run(&mut Pipeline::new(), &packets(&split(&frames), 2, 0));
        assert_eq!(out.len(), expected.len() * 2);
        for (i, &s) in expected.iter().enumerate() {
            assert_eq!((out[2 * i], out[2 * i + 1]), (s, s));
        }
    }

    #[test]
    fn a_48_khz_stream_is_converted_to_the_players_rate_and_stays_clean() {
        let (frames, expected) = vector(REAL_48K);
        let mut p = Pipeline::new();
        let out = run(&mut p, &packets(&split(&frames), 8, 0));
        assert_eq!(p.stats().rate, Some(48_000));
        let in_frames = expected.len() / 2;
        let out_frames = out.len() / 2;
        let want = in_frames * 147 / 160;
        assert!(
            (want.saturating_sub(2)..=want + 2).contains(&out_frames),
            "{out_frames} vs {want}"
        );
        // the source is a left 440 Hz / right 880 Hz tone; both come through
        for (ch, f) in [(0usize, 440.0), (1, 880.0)] {
            let (amp, resid) = fit_channel(&out, ch, f, 44_100.0, 1_500);
            let (ref_amp, _) = fit_channel(&expected, ch, f, 48_000.0, 1_500);
            assert!(
                (amp / ref_amp - 1.0).abs() < 0.01,
                "channel {ch}: {amp:.0} vs {ref_amp:.0}"
            );
            assert!(
                resid < 0.02,
                "channel {ch}: {resid:.4} of the signal is not the tone"
            );
        }
    }

    /// Amplitude of the best sine of `freq` in one channel of interleaved
    /// stereo, and what is left over relative to the signal.
    fn fit_channel(
        pcm: &[i16],
        ch: usize,
        freq: f64,
        rate: f64,
        skip: usize,
    ) -> (f64, f64) {
        use std::f64::consts::PI;
        let frames = pcm.len() / 2;
        let (mut cc, mut ss, mut sx, mut sy) = (0.0, 0.0, 0.0, 0.0);
        for n in skip..frames - skip {
            let t = 2.0 * PI * freq * n as f64 / rate;
            let x = f64::from(pcm[2 * n + ch]);
            cc += t.cos() * t.cos();
            ss += t.sin() * t.sin();
            sx += x * t.cos();
            sy += x * t.sin();
        }
        let (a, b) = (sx / cc, sy / ss);
        let (mut resid, mut power) = (0.0, 0.0);
        for n in skip..frames - skip {
            let t = 2.0 * PI * freq * n as f64 / rate;
            let x = f64::from(pcm[2 * n + ch]);
            resid += (x - (a * t.cos() + b * t.sin())).powi(2);
            power += x * x;
        }
        ((a * a + b * b).sqrt(), (resid / power.max(1.0)).sqrt())
    }

    #[test]
    fn what_never_arrived_is_replaced_by_the_same_length_of_quiet() {
        let (frames, expected) = vector(XQ_44K);
        let all = split(&frames);
        let pk = packets(&all, 4, 0); // 6 packets of 4 frames = 512 samples a channel each
        let mut p = Pipeline::new();
        let mut out = Vec::new();
        p.push(&pk[0], &mut out).unwrap();
        p.push(&pk[1], &mut out).unwrap();
        let before = out.len();
        // packets 2 and 3 are lost
        p.push(&pk[4], &mut out).unwrap();
        assert_eq!(p.stats().lost_packets, 2);
        let per_packet = 4 * 128 * 2;
        let gap = &out[before..before + 2 * per_packet];
        assert!(gap.iter().all(|&s| s == 0), "the hole is quiet");
        assert_eq!(
            out.len(),
            before + 2 * per_packet + per_packet,
            "the stream keeps its length"
        );
        assert_eq!(p.stats().concealed, 2 * 4 * 128);
        let _ = expected;
    }

    #[test]
    fn a_damaged_frame_is_one_frames_quiet_and_the_next_still_plays() {
        let (frames, _) = vector(XQ_44K);
        let mut all = split(&frames);
        let clean = run(&mut Pipeline::new(), &packets(&all, 4, 0));
        all[5][3] ^= 0xff; // the frame's CRC
        let mut p = Pipeline::new();
        let out = run(&mut p, &packets(&all, 4, 0));
        assert_eq!(out.len(), clean.len(), "same length");
        assert_eq!(p.stats().bad_frames, 1);
        let at = 5 * 128 * 2;
        assert!(
            out[at..at + 256].iter().all(|&s| s == 0),
            "that frame is quiet"
        );
        assert_eq!(
            &out[..at],
            &clean[..at],
            "everything before it is untouched"
        );
        assert_eq!(p.stats().frames, 23);
        assert_eq!(p.stats().concealed, 128, "one frame of quiet is counted");
    }

    #[test]
    fn a_long_gap_is_a_restart_and_the_stream_goes_on() {
        let (frames, _) = vector(XQ_44K);
        let all = split(&frames);
        let mut p = Pipeline::new();
        let mut out = Vec::new();
        for pk in packets(&all[..8], 4, 0) {
            p.push(&pk, &mut out).unwrap();
        }
        let before = out.len();
        for pk in packets(&all[8..16], 4, 5_000) {
            p.push(&pk, &mut out).unwrap();
        }
        assert_eq!(p.stats().restarts, 1);
        assert_eq!(
            p.stats().lost_packets,
            0,
            "no thousand-packet hole is made up"
        );
        assert_eq!(out.len(), before + 8 * 128 * 2);
    }

    #[test]
    fn after_a_restart_the_stream_is_decoded_as_if_it_had_just_begun() {
        for (vec, per) in [(XQ_44K, 4usize), (REAL_48K, 8)] {
            let (frames, _) = vector(vec);
            let all = split(&frames);
            let first = packets(&all[..8], per, 0);
            let second = packets(&all[8..16], per, 5_000);
            let mut p = Pipeline::new();
            let mut out = Vec::new();
            for pk in &first {
                p.push(pk, &mut out).unwrap();
            }
            let before = out.len();
            for pk in &second {
                p.push(pk, &mut out).unwrap();
            }
            assert_eq!(p.stats().restarts, 1);
            let mut fresh = Pipeline::new();
            let mut want = Vec::new();
            for pk in &second {
                fresh.push(pk, &mut want).unwrap();
            }
            assert_eq!(
                &out[before..],
                &want[..],
                "nothing of the earlier run is carried into the new one"
            );
        }
    }

    #[test]
    fn a_hole_before_any_audio_is_counted_and_nothing_is_made_up() {
        let (frames, expected) = vector(XQ_44K);
        let all = split(&frames);
        let junk = crate::rtp::packet(10, &[&[0u8; 12][..]]);
        let good = packets(&all[..4], 4, 13);
        let mut p = Pipeline::new();
        let mut out = Vec::new();
        p.push(&junk, &mut out).unwrap();
        assert_eq!(p.stats().bad_frames, 1);
        p.push(&good[0], &mut out).unwrap();
        assert_eq!(p.stats().lost_packets, 2, "the hole is counted");
        assert_eq!(
            p.stats().concealed,
            0,
            "but there is nothing to size it by"
        );
        assert_eq!(out, expected[..4 * 128 * 2].to_vec());
    }

    #[test]
    fn a_packet_with_no_audio_does_not_forget_how_long_a_packet_is() {
        let (frames, _) = vector(XQ_44K);
        let all = split(&frames);
        let pk = packets(&all[..8], 4, 0); // seq 0 and 1
        let junk = crate::rtp::packet(2, &[&[0u8; 12][..]]);
        let later = packets(&all[8..12], 4, 4); // seq 4: seq 3 never came
        let mut p = Pipeline::new();
        let mut out = Vec::new();
        p.push(&pk[0], &mut out).unwrap();
        p.push(&pk[1], &mut out).unwrap();
        p.push(&junk, &mut out).unwrap();
        let before = out.len();
        p.push(&later[0], &mut out).unwrap();
        assert_eq!(p.stats().lost_packets, 1);
        assert_eq!(
            p.stats().concealed,
            4 * 128,
            "the hole is as long as a packet of audio was"
        );
        assert_eq!(out.len(), before + 2 * 4 * 128 * 2);
    }

    #[test]
    fn a_source_that_numbers_again_from_a_lower_place_is_played_after_a_moment()
    {
        let (frames, _) = vector(XQ_44K);
        let all = split(&frames);
        let mut p = Pipeline::new();
        let mut out = Vec::new();
        for pk in packets(&all[..8], 1, 30_000) {
            p.push(&pk, &mut out).unwrap();
        }
        let before = out.len();
        // sixteen more frames, one a packet, numbered from far behind
        for pk in packets(&all[8..24], 1, 100) {
            p.push(&pk, &mut out).unwrap();
        }
        let s = p.stats();
        assert_eq!(s.bad_packets, u64::from(crate::rtp::RESYNC_AFTER) - 1);
        assert_eq!(s.restarts, 1);
        assert_eq!(
            out.len() - before,
            (16 - (crate::rtp::RESYNC_AFTER as usize - 1)) * 128 * 2,
            "everything after the few dropped is played"
        );
    }

    #[test]
    fn old_and_duplicated_packets_are_dropped() {
        let (frames, expected) = vector(XQ_44K);
        let pk = packets(&split(&frames), 4, 0);
        let mut p = Pipeline::new();
        let mut out = Vec::new();
        for i in [0usize, 1, 1, 0, 2, 3, 4, 5] {
            p.push(&pk[i], &mut out).unwrap();
        }
        assert_eq!(out, expected);
        assert_eq!(p.stats().bad_packets, 2, "the second 1 and the late 0");
    }

    #[test]
    fn a_rate_the_sink_does_not_serve_is_refused_not_played_wrong() {
        let (frames, _) = vector(RATE_32K);
        let pk = packets(&split(&frames), 4, 0);
        let mut p = Pipeline::new();
        let mut out = Vec::new();
        assert_eq!(
            p.push(&pk[0], &mut out),
            Err(PipelineError::UnsupportedRate(32_000))
        );
        assert!(out.is_empty());
    }

    #[test]
    fn a_source_that_changes_rate_midway_is_followed() {
        let (f48, _) = vector(REAL_48K);
        let (f44, e44) = vector(XQ_44K);
        let mut p = Pipeline::new();
        let mut out = Vec::new();
        for pk in packets(&split(&f48)[..8], 8, 0) {
            p.push(&pk, &mut out).unwrap();
        }
        let before = out.len();
        for pk in packets(&split(&f44), 4, 1) {
            p.push(&pk, &mut out).unwrap();
        }
        assert_eq!(p.stats().rate, Some(44_100));
        assert_eq!(
            &out[before..],
            &e44[..],
            "the 44.1 kHz part is passed through unchanged"
        );
    }

    #[test]
    fn garbage_never_panics_and_never_makes_noise_of_its_own() {
        let mut p = Pipeline::new();
        let mut out = Vec::new();
        let mut x: u64 = 0xdead_beef_cafe_f00d;
        for i in 0..20_000u16 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = (x % 200) as usize + 13;
            let mut buf: Vec<u8> =
                (0..len).map(|k| (x >> (k % 56)) as u8).collect();
            buf[0] = 0x80;
            buf[2] = (i >> 8) as u8;
            buf[3] = i as u8;
            buf[12] = 0x04;
            if len > 20 && x % 4 != 0 {
                buf[13] = 0x9c; // a frame header with a random body
            }
            let _ = p.push(&buf, &mut out);
        }
        assert!(out.len() < 20_000 * 2 * 128 * 16, "bounded");
    }
}
