// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! 48 kHz to 44.1 kHz, for sources that choose 48 kHz.
//!
//! The player's capture is 44.1 kHz. A Bluetooth source may choose either of
//! the two rates the sink offers, and the phones and computers seen so far
//! choose 48 kHz when both are on offer. 44.1 kHz streams pass through
//! untouched; this converts the other.
//!
//! The ratio is exactly 147/160, so the conversion is a polyphase filter with
//! 147 phases: for each output sample, the 144 input samples around it are
//! weighted by a Kaiser-windowed sinc cut at 20 kHz and added. That keeps the
//! passband flat to 19 kHz and puts everything the 44.1 kHz rate cannot carry
//! (above 22.05 kHz) at least 85 dB down, which is below what the codec
//! itself leaves. No dither: the output is the rounded sum.
//!
//! It is a small, fixed, allocation-free-in-the-loop filter; the cost is about
//! 13 million multiply-adds a second for stereo.

use std::f64::consts::PI;

/// Output rate over the greatest common divisor of the two rates.
const UP: usize = 147;
/// Input rate over the greatest common divisor of the two rates.
const DOWN: usize = 160;
/// Input samples that contribute to one output sample.
const TAPS: usize = 144;
/// Cutoff of the filter, in Hz at the input rate.
const CUTOFF_HZ: f64 = 20_000.0;
/// Kaiser window shape: about 90 dB of stopband.
const KAISER_BETA: f64 = 9.0;
/// The input rate this converts from.
pub const INPUT_RATE: u32 = 48_000;
/// The output rate this converts to.
pub const OUTPUT_RATE: u32 = 44_100;

/// The zeroth-order modified Bessel function of the first kind.
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..60 {
        term *= q / (k as f64 * k as f64);
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-12 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    }
}

/// The filter's weights, phase by phase, each phase adding up to one.
fn coefficients() -> Vec<f32> {
    let n = TAPS * UP;
    let centre = (n as f64 - 1.0) / 2.0;
    let fc = CUTOFF_HZ / (f64::from(INPUT_RATE) * UP as f64);
    let i0_beta = bessel_i0(KAISER_BETA);
    let prototype: Vec<f64> = (0..n)
        .map(|m| {
            let r = (m as f64 - centre) / centre;
            let window = bessel_i0(KAISER_BETA * (1.0 - r * r).max(0.0).sqrt())
                / i0_beta;
            2.0 * fc * sinc(2.0 * fc * (m as f64 - centre)) * window
        })
        .collect();
    let mut out = vec![0.0f32; n];
    for phase in 0..UP {
        let gain: f64 = (0..TAPS).map(|j| prototype[phase + j * UP]).sum();
        for j in 0..TAPS {
            out[phase * TAPS + j] = (prototype[phase + j * UP] / gain) as f32;
        }
    }
    out
}

/// A stereo, streaming 48 kHz to 44.1 kHz converter.
pub struct Resampler {
    coeff: Vec<f32>,
    /// Per channel: the last `TAPS - 1` input samples, then what is new.
    buf: [Vec<f32>; 2],
    /// Index in `buf` of the input sample the next output is built on.
    base: usize,
    /// Which of the 147 phases the next output is at.
    phase: usize,
}

impl Resampler {
    /// A converter at the start of a stream.
    pub fn new() -> Self {
        Self {
            coeff: coefficients(),
            buf: [vec![0.0; TAPS - 1], vec![0.0; TAPS - 1]],
            base: TAPS - 1,
            phase: 0,
        }
    }

    /// Forget the stream: the next input starts from silence.
    pub fn reset(&mut self) {
        for b in &mut self.buf {
            b.clear();
            b.resize(TAPS - 1, 0.0);
        }
        self.base = TAPS - 1;
        self.phase = 0;
    }

    /// Convert interleaved stereo `input` (48 kHz) and append the interleaved
    /// stereo result (44.1 kHz) to `out`. A trailing odd sample is ignored.
    pub fn process(&mut self, input: &[i16], out: &mut Vec<i16>) {
        for frame in input.chunks_exact(2) {
            self.buf[0].push(f32::from(frame[0]));
            self.buf[1].push(f32::from(frame[1]));
        }
        let len = self.buf[0].len();
        while self.base < len {
            let w = &self.coeff[self.phase * TAPS..(self.phase + 1) * TAPS];
            for channel in &self.buf {
                // newest first: tap j weights the sample j before `base`
                let history = &channel[self.base + 1 - TAPS..=self.base];
                let acc: f32 =
                    history.iter().rev().zip(w).map(|(x, c)| x * c).sum();
                out.push(acc.round().clamp(-32768.0, 32767.0) as i16);
            }
            self.phase += DOWN;
            self.base += self.phase / UP;
            self.phase %= UP;
        }
        // keep only what later outputs still reach back to
        let keep_from = self.base + 1 - TAPS;
        for b in &mut self.buf {
            b.drain(..keep_from.min(b.len()));
        }
        self.base -= keep_from;
    }

    /// Samples of delay the filter adds, at the output rate, for tests and
    /// for the stream's start-up allowance.
    pub fn delay_frames() -> usize {
        TAPS / 2 * OUTPUT_RATE as usize / INPUT_RATE as usize
    }
}

impl Default for Resampler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo_sine(freq: f64, amp: f64, frames: usize, rate: f64) -> Vec<i16> {
        let mut v = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let s = (amp * (2.0 * PI * freq * n as f64 / rate).sin()).round()
                as i16;
            v.push(s);
            v.push(s);
        }
        v
    }

    fn convert(input: &[i16]) -> Vec<i16> {
        let mut r = Resampler::new();
        let mut out = Vec::new();
        r.process(input, &mut out);
        out
    }

    /// Amplitude and the residual of the best-fitting sine of `freq` in the
    /// left channel of `pcm` (interleaved stereo) at `rate`, ignoring `skip`
    /// frames at each end.
    fn fit(pcm: &[i16], freq: f64, rate: f64, skip: usize) -> (f64, f64) {
        let frames = pcm.len() / 2;
        let (mut sc, mut ss, mut cc, mut ssn, mut sx, mut sy) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let _ = (&mut sc, &mut ss);
        let idx = skip..frames - skip;
        for n in idx.clone() {
            let t = 2.0 * PI * freq * n as f64 / rate;
            let (s, c) = (t.sin(), t.cos());
            let x = f64::from(pcm[2 * n]);
            cc += c * c;
            ssn += s * s;
            sx += x * c;
            sy += x * s;
        }
        let (a, b) = (sx / cc, sy / ssn);
        let amp = (a * a + b * b).sqrt();
        let mut resid = 0.0;
        let mut power = 0.0;
        for n in idx {
            let t = 2.0 * PI * freq * n as f64 / rate;
            let fit = a * t.cos() + b * t.sin();
            let x = f64::from(pcm[2 * n]);
            resid += (x - fit) * (x - fit);
            power += x * x;
        }
        (amp, (resid / power.max(1e-9)).sqrt())
    }

    fn db(x: f64) -> f64 {
        20.0 * x.max(1e-12).log10()
    }

    #[test]
    fn the_ratio_is_exact_and_the_length_follows() {
        assert_eq!(
            UP * INPUT_RATE as usize,
            DOWN * OUTPUT_RATE as usize * UP / DOWN * DOWN / UP * UP / UP
        );
        assert_eq!(INPUT_RATE as usize * UP, OUTPUT_RATE as usize * DOWN);
        let out = convert(&stereo_sine(1000.0, 10_000.0, 48_000, 48_000.0));
        let frames = out.len() / 2;
        assert!(
            (44_099..=44_101).contains(&frames),
            "{frames} frames out of 48000 in"
        );
    }

    #[test]
    fn the_passband_is_flat_to_nineteen_kilohertz() {
        for f in [100.0, 1_000.0, 5_000.0, 10_000.0, 15_000.0, 19_000.0] {
            let out = convert(&stereo_sine(f, 16_000.0, 96_000, 48_000.0));
            let (amp, _) = fit(&out, f, 44_100.0, 3_000);
            println!("passband {f:>7.0} Hz: {:+.4} dB", db(amp / 16_000.0));
            assert!(
                db(amp / 16_000.0).abs() < 0.05,
                "{f} Hz: {:.3} dB",
                db(amp / 16_000.0)
            );
        }
    }

    #[test]
    fn a_tone_comes_out_clean() {
        for f in [440.0, 1_000.0, 12_345.0] {
            let out = convert(&stereo_sine(f, 16_000.0, 96_000, 48_000.0));
            let (_, resid) = fit(&out, f, 44_100.0, 3_000);
            println!("clean {f:>7.0} Hz: distortion+noise {:.1} dB", db(resid));
            // 16-bit rounding alone is about -90 dB for this level
            assert!(
                db(resid) < -80.0,
                "{f} Hz: distortion and noise {:.1} dB",
                db(resid)
            );
        }
    }

    #[test]
    fn what_the_lower_rate_cannot_carry_is_pushed_far_down() {
        // A 23.5 kHz tone at 48 kHz would fold to 20.6 kHz at 44.1 kHz.
        let out = convert(&stereo_sine(23_500.0, 16_000.0, 96_000, 48_000.0));
        let (amp, _) = fit(&out, 20_600.0, 44_100.0, 3_000);
        println!(
            "alias of 23.5 kHz at 20.6 kHz: {:.1} dB",
            db(amp / 16_000.0)
        );
        assert!(
            db(amp / 16_000.0) < -80.0,
            "alias at {:.1} dB",
            db(amp / 16_000.0)
        );
        // and 22.5 kHz (folds to 21.6 kHz)
        let out = convert(&stereo_sine(22_500.0, 16_000.0, 96_000, 48_000.0));
        let (amp, _) = fit(&out, 21_600.0, 44_100.0, 3_000);
        println!(
            "alias of 22.5 kHz at 21.6 kHz: {:.1} dB",
            db(amp / 16_000.0)
        );
        assert!(
            db(amp / 16_000.0) < -80.0,
            "alias at {:.1} dB",
            db(amp / 16_000.0)
        );
    }

    #[test]
    fn chunking_changes_nothing() {
        let input = stereo_sine(3_000.0, 12_000.0, 20_000, 48_000.0);
        let whole = convert(&input);
        for chunk_frames in [1usize, 7, 160, 960, 4_999] {
            let mut r = Resampler::new();
            let mut out = Vec::new();
            for c in input.chunks(chunk_frames * 2) {
                r.process(c, &mut out);
            }
            assert_eq!(out, whole, "chunks of {chunk_frames} frames");
        }
    }

    #[test]
    fn silence_stays_silence_and_a_constant_stays_constant() {
        assert!(convert(&vec![0i16; 20_000]).iter().all(|&s| s == 0));
        let out = convert(&vec![10_000i16; 40_000]);
        for s in &out[2_000..out.len() - 2_000] {
            assert_eq!(*s, 10_000);
        }
    }

    #[test]
    fn full_scale_saturates_and_never_wraps() {
        let mut v = Vec::new();
        for n in 0..20_000 {
            let s = if (n / 5) % 2 == 0 { i16::MAX } else { i16::MIN };
            v.extend_from_slice(&[s, s]);
        }
        let out = convert(&v);
        assert!(!out.is_empty());
        // a wrapped sample would flip sign in the middle of a run of the other
        let max = out.iter().copied().max().unwrap();
        let min = out.iter().copied().min().unwrap();
        assert!(max > 20_000 && min < -20_000, "{min}..{max}");
    }

    #[test]
    fn the_two_channels_stay_apart() {
        let mut v = Vec::new();
        for n in 0..20_000 {
            let l = (10_000.0 * (2.0 * PI * 440.0 * n as f64 / 48_000.0).sin())
                as i16;
            v.extend_from_slice(&[l, 0]);
        }
        let out = convert(&v);
        assert!(
            out.chunks_exact(2).all(|f| f[1] == 0),
            "the silent channel stays silent"
        );
        assert!(out.chunks_exact(2).any(|f| f[0].abs() > 9_000));
    }

    #[test]
    fn a_reset_forgets_the_stream() {
        let input = stereo_sine(1_000.0, 12_000.0, 5_000, 48_000.0);
        let mut r = Resampler::new();
        let mut first = Vec::new();
        r.process(&input, &mut first);
        r.reset();
        let mut again = Vec::new();
        r.process(&input, &mut again);
        assert_eq!(first, again);
    }

    #[test]
    fn the_filter_adds_a_known_small_delay() {
        assert!(
            Resampler::delay_frames() < 100,
            "{}",
            Resampler::delay_frames()
        );
    }
}
