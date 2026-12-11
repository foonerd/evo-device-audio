// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! Streams for the tests: real SBC frames from the decoder's conformance
//! vectors, and the PCM the reference decoder made of them, wrapped in the
//! packets a source would send.

use evo_sbc::FrameHeader;

use crate::rtp::packet;

/// A recording of a real A2DP source: 96 frames, 48 kHz joint stereo, a left
/// 440 Hz / right 880 Hz tone.
pub(crate) const REAL_48K: &[u8] =
    include_bytes!("../../../crates/evo-sbc/tests/vectors/real_a2dp_48k_joint_bp53_96frames.sbcv");
/// 24 frames, 44.1 kHz joint stereo, bitpool 76.
pub(crate) const XQ_44K: &[u8] = include_bytes!(
    "../../../crates/evo-sbc/tests/vectors/a2dp_xq_44k_joint.sbcv"
);
/// 4 frames, 44.1 kHz mono.
pub(crate) const MONO_44K: &[u8] =
    include_bytes!("../../../crates/evo-sbc/tests/vectors/f44_mono_8sb_16blk_loudness_bp35.sbcv");
/// 4 frames at 32 kHz, a rate the sink does not serve.
pub(crate) const RATE_32K: &[u8] =
    include_bytes!("../../../crates/evo-sbc/tests/vectors/f32_joint_8sb_16blk_loudness_bp32.sbcv");

/// A vector file: its frames and the PCM the reference decoded them to.
pub(crate) fn vector(raw: &[u8]) -> (Vec<u8>, Vec<i16>) {
    assert_eq!(&raw[..4], b"SBCV");
    let frames = u32::from_le_bytes(raw[6..10].try_into().unwrap()) as usize;
    let pcm = raw[14 + frames..]
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    (raw[14..14 + frames].to_vec(), pcm)
}

/// The frames of a run, one `Vec` per frame.
pub(crate) fn split(frames: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < frames.len() {
        let n = FrameHeader::parse(&frames[at..]).unwrap().frame_len();
        out.push(frames[at..at + n].to_vec());
        at += n;
    }
    out
}

/// Packets of `per` frames each, numbered from `first`.
pub(crate) fn packets(
    frames: &[Vec<u8>],
    per: usize,
    first: u16,
) -> Vec<Vec<u8>> {
    frames
        .chunks(per)
        .enumerate()
        .map(|(i, c)| {
            let refs: Vec<&[u8]> = c.iter().map(|f| f.as_slice()).collect();
            packet(first.wrapping_add(i as u16), &refs)
        })
        .collect()
}
