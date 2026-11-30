// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The packets of an A2DP stream.
//!
//! Each packet is an RTP header, one byte that says how many SBC frames
//! follow (and whether a frame is split across packets), and the frames. The
//! packets come from a radio: any of them may be short, old, duplicated,
//! missing or nonsense, and none of that may do more than cost a moment of
//! audio.

/// The fixed part of an RTP header.
const RTP_FIXED: usize = 12;

/// How far back in sequence a packet may be and still be taken as a
/// straggler to drop rather than the start of a new run.
const STRAGGLER: u16 = 0x8000;

/// More lost packets than this are not concealed one by one: the stream is
/// taken as restarted.
pub const MAX_CONCEALED_PACKETS: u16 = 256;

/// This many packets in a row that all look older than the last are not
/// stragglers: the source began its numbering again, and the run restarts
/// from them. (A lab source did exactly that, and without this every packet
/// of the new run was dropped until its numbers passed the old ones.)
pub const RESYNC_AFTER: u16 = 8;

/// Why a packet gave no frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpError {
    /// Shorter than the headers it must have.
    TooShort,
    /// Not RTP version 2.
    BadVersion,
    /// A frame split across packets. SBC frames are far smaller than the link's
    /// packets, so a source that does this is not one this sink serves.
    Fragmented,
    /// The payload header promises no frames.
    NoFrames,
    /// A packet that arrived after a later one (or twice).
    Stale,
}

/// What one packet held.
#[derive(Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    /// The packet's sequence number.
    pub seq: u16,
    /// Packets missing between the previous one and this (0 when none).
    pub lost: u16,
    /// `true` when so many were missing that the run is taken as a restart.
    pub restarted: bool,
    /// The payload after the headers: the SBC frames, back to back.
    pub frames: &'a [u8],
    /// How many frames the payload header says there are.
    pub count: u8,
}

/// Reads packets one after another and keeps count of the sequence.
#[derive(Debug, Default)]
pub struct Depacketizer {
    last: Option<u16>,
    /// Packets in a row that looked older than `last`.
    behind: u16,
}

impl Depacketizer {
    /// A reader at the start of a stream.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget the sequence: the next packet starts a run.
    pub fn reset(&mut self) {
        self.last = None;
        self.behind = 0;
    }

    /// Read one packet. A packet that is not a good one changes nothing.
    pub fn parse<'a>(
        &mut self,
        packet: &'a [u8],
    ) -> Result<Packet<'a>, RtpError> {
        if packet.len() < RTP_FIXED + 1 {
            return Err(RtpError::TooShort);
        }
        let b0 = packet[0];
        if b0 >> 6 != 2 {
            return Err(RtpError::BadVersion);
        }
        let padding = b0 & 0x20 != 0;
        let extension = b0 & 0x10 != 0;
        let csrc = usize::from(b0 & 0x0f);
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let mut at = RTP_FIXED + 4 * csrc;
        if extension {
            let ext = packet.get(at + 2..at + 4).ok_or(RtpError::TooShort)?;
            at += 4 + 4 * usize::from(u16::from_be_bytes([ext[0], ext[1]]));
        }
        let mut end = packet.len();
        if padding {
            let pad = usize::from(*packet.last().ok_or(RtpError::TooShort)?);
            end = end.checked_sub(pad).ok_or(RtpError::TooShort)?;
        }
        if at + 1 > end {
            return Err(RtpError::TooShort);
        }
        let header = packet[at];
        if header & 0x80 != 0 {
            return Err(RtpError::Fragmented);
        }
        let count = header & 0x0f;
        if count == 0 {
            return Err(RtpError::NoFrames);
        }
        let frames = &packet[at + 1..end];

        let (lost, restarted) = match self.last {
            None => (0, false),
            Some(last) => {
                let step = seq.wrapping_sub(last);
                if step == 0 {
                    return Err(RtpError::Stale);
                }
                if step >= STRAGGLER {
                    self.behind += 1;
                    if self.behind < RESYNC_AFTER {
                        return Err(RtpError::Stale);
                    }
                    // the numbering began again: this is a new run
                    (0, true)
                } else {
                    let lost = step - 1;
                    if lost > MAX_CONCEALED_PACKETS {
                        (0, true)
                    } else {
                        (lost, false)
                    }
                }
            }
        };
        self.last = Some(seq);
        self.behind = 0;
        Ok(Packet {
            seq,
            lost,
            restarted,
            frames,
            count,
        })
    }
}

#[cfg(test)]
pub(crate) fn packet(seq: u16, frames: &[&[u8]]) -> Vec<u8> {
    let mut p = vec![0x80, 0x60];
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&u32::from(seq).wrapping_mul(960).to_be_bytes());
    p.extend_from_slice(&1u32.to_be_bytes());
    p.push(frames.len() as u8 & 0x0f);
    for f in frames {
        p.extend_from_slice(f);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_gives_its_sequence_and_its_frames() {
        let mut d = Depacketizer::new();
        let p = packet(7, &[&[1, 2, 3], &[4, 5]]);
        let got = d.parse(&p).unwrap();
        assert_eq!(
            (got.seq, got.lost, got.restarted, got.count),
            (7, 0, false, 2)
        );
        assert_eq!(got.frames, &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn missing_packets_are_counted_and_the_run_goes_on() {
        let mut d = Depacketizer::new();
        d.parse(&packet(10, &[&[0]])).unwrap();
        assert_eq!(d.parse(&packet(11, &[&[0]])).unwrap().lost, 0);
        assert_eq!(d.parse(&packet(15, &[&[0]])).unwrap().lost, 3);
    }

    #[test]
    fn the_sequence_wraps() {
        let mut d = Depacketizer::new();
        d.parse(&packet(0xfffe, &[&[0]])).unwrap();
        assert_eq!(d.parse(&packet(0xffff, &[&[0]])).unwrap().lost, 0);
        assert_eq!(d.parse(&packet(0, &[&[0]])).unwrap().lost, 0);
        assert_eq!(d.parse(&packet(2, &[&[0]])).unwrap().lost, 1);
    }

    #[test]
    fn a_duplicate_or_an_old_packet_is_dropped_and_changes_nothing() {
        let mut d = Depacketizer::new();
        d.parse(&packet(100, &[&[0]])).unwrap();
        d.parse(&packet(101, &[&[0]])).unwrap();
        assert_eq!(d.parse(&packet(101, &[&[0]])), Err(RtpError::Stale));
        assert_eq!(d.parse(&packet(99, &[&[0]])), Err(RtpError::Stale));
        assert_eq!(
            d.parse(&packet(102, &[&[0]])).unwrap().lost,
            0,
            "the run is intact"
        );
    }

    #[test]
    fn a_source_that_begins_its_numbering_again_is_followed_after_a_few_packets(
    ) {
        let mut d = Depacketizer::new();
        for seq in 30_000..30_010u16 {
            d.parse(&packet(seq, &[&[0]])).unwrap();
        }
        // the new run starts far behind: the first few are dropped ...
        for seq in 100..100 + RESYNC_AFTER - 1 {
            assert_eq!(d.parse(&packet(seq, &[&[0]])), Err(RtpError::Stale));
        }
        // ... then it is taken as a restart, and the run goes on from there
        let first = packet(100 + RESYNC_AFTER - 1, &[&[0]]);
        let got = d.parse(&first).unwrap();
        assert!(got.restarted);
        assert_eq!(got.lost, 0);
        let second = packet(100 + RESYNC_AFTER, &[&[0]]);
        let next = d.parse(&second).unwrap();
        assert!(!next.restarted);
        assert_eq!(next.lost, 0);
    }

    #[test]
    fn a_few_stragglers_do_not_make_a_restart_and_a_good_packet_forgives_them()
    {
        let mut d = Depacketizer::new();
        d.parse(&packet(1_000, &[&[0]])).unwrap();
        for round in 0..3 {
            for k in 0..RESYNC_AFTER - 1 {
                assert_eq!(
                    d.parse(&packet(10 + k, &[&[0]])),
                    Err(RtpError::Stale),
                    "round {round}"
                );
            }
            // the run itself carries on: never seven in a row, so no restart
            let good = packet(1_001 + round, &[&[0]]);
            let got = d.parse(&good).unwrap();
            assert!(!got.restarted, "round {round}");
        }
        // repeats of the same number are never counted towards a restart
        for _ in 0..50 {
            assert_eq!(d.parse(&packet(1_003, &[&[0]])), Err(RtpError::Stale));
        }
        let next = packet(1_004, &[&[0]]);
        assert_eq!(d.parse(&next).unwrap().lost, 0);
    }

    #[test]
    fn a_long_silence_is_a_restart_not_a_hole_to_fill() {
        let mut d = Depacketizer::new();
        d.parse(&packet(10, &[&[0]])).unwrap();
        let late = packet(10 + MAX_CONCEALED_PACKETS + 5, &[&[0]]);
        let got = d.parse(&late).unwrap();
        assert!(got.restarted);
        assert_eq!(got.lost, 0);
        // exactly the limit is still concealed
        let mut d = Depacketizer::new();
        d.parse(&packet(10, &[&[0]])).unwrap();
        let edge = packet(10 + MAX_CONCEALED_PACKETS + 1, &[&[0]]);
        let got = d.parse(&edge).unwrap();
        assert!(!got.restarted);
        assert_eq!(got.lost, MAX_CONCEALED_PACKETS);
    }

    #[test]
    fn what_is_not_a_good_packet_is_an_error_and_never_a_panic() {
        let mut d = Depacketizer::new();
        assert_eq!(d.parse(&[]), Err(RtpError::TooShort));
        assert_eq!(d.parse(&[0x80; 12]), Err(RtpError::TooShort));
        let mut bad = packet(1, &[&[1]]);
        bad[0] = 0x40; // version 1
        assert_eq!(d.parse(&bad), Err(RtpError::BadVersion));
        let mut frag = packet(1, &[&[1]]);
        frag[12] |= 0x80;
        assert_eq!(d.parse(&frag), Err(RtpError::Fragmented));
        let mut none = packet(1, &[&[1]]);
        none[12] = 0;
        assert_eq!(d.parse(&none), Err(RtpError::NoFrames));
        // an extension or CSRC list that runs off the end
        let mut ext = packet(1, &[&[1]]);
        ext[0] |= 0x10;
        assert!(d.parse(&ext).is_err());
        let mut csrc = packet(1, &[&[1]]);
        csrc[0] |= 0x0f;
        assert!(d.parse(&csrc).is_err());
        // padding longer than the packet
        let mut pad = packet(1, &[&[1]]);
        pad[0] |= 0x20;
        *pad.last_mut().unwrap() = 200;
        assert_eq!(d.parse(&pad), Err(RtpError::TooShort));
        // none of that disturbed the run
        assert_eq!(d.parse(&packet(5, &[&[1]])).unwrap().lost, 0);
    }

    #[test]
    fn csrc_extension_and_padding_are_skipped_over() {
        let mut d = Depacketizer::new();
        let mut p = vec![0x80 | 0x20 | 0x10 | 0x02, 0x60, 0, 9];
        p.extend_from_slice(&[0; 8]); // timestamp, ssrc
        p.extend_from_slice(&[0; 8]); // two CSRCs
        p.extend_from_slice(&[0xbe, 0xde, 0, 1, 0, 0, 0, 0]); // one-word extension
        p.push(0x01); // one frame
        p.extend_from_slice(&[0xaa, 0xbb]);
        p.extend_from_slice(&[0, 0, 3]); // three bytes of padding
        let got = d.parse(&p).unwrap();
        assert_eq!(got.frames, &[0xaa, 0xbb]);
        assert_eq!(got.seq, 9);
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut d = Depacketizer::new();
        let mut x: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..50_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = (x % 90) as usize;
            let mut buf: Vec<u8> =
                (0..len).map(|i| (x >> (i % 56)) as u8).collect();
            if len > 2 && x % 3 != 0 {
                buf[0] = 0x80 | (buf[0] & 0x3f);
            }
            let _ = d.parse(&buf);
        }
    }
}
