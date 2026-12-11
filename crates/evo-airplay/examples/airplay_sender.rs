// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! Send a file of raw AAC-LC frames to an AirPlay 2 receiver, as a sender
//! would, and report each step. Test tooling for bench work against a real
//! receiver; the frames file is length-prefixed (a big-endian `u32`, then the
//! frame), as in `tests/data/tone_lr.frames`.
//!
//! ```text
//! airplay_sender HOST PORT FRAMES [--password PW] [--pause] [--seek]
//!     [--loop N] [--meta "TITLE|ARTIST|ALBUM"] [--volume DB] [--hold SECS]
//!     [--no-teardown] [--dacp DACP-ID/ACTIVE-REMOTE]
//!     [--progress ELAPSED_S/TOTAL_S] [--artwork FILE] [--realtime] [--flush] [--next "T|A|B[@SECONDS]"]
//! ```
//!
//! `--pause` pauses two seconds in for three seconds, then resumes; `--seek`
//! flushes to the middle of the stream two seconds in. `--loop N` sends the
//! frames N times over, for a stream that lasts; `--meta` and `--volume` say
//! what the sender's display would; `--hold SECS` keeps the session open that
//! long and reports (exit code 3) if the receiver closes the connection
//! first; `--no-teardown` leaves without saying goodbye. `--dacp` puts
//! `DACP-ID` and `Active-Remote` on every request, as a sender with a remote
//! control does; `--progress` says how far into a track of that length the
//! sender is; `--artwork` sends a JPEG or PNG cover. `--realtime` sends the
//! frames as a realtime stream — type 96, Apple Lossless, 352 frames to a
//! packet, UDP, paced as the audio plays — so FRAMES must be Apple Lossless
//! frames (`tests/data/tone_lr_alac.frames`), not AAC. With `--realtime`,
//! `--flush` sends a plain `FLUSH` a third of the way through, naming the
//! timestamp of the next packet, and reports the answer. With `--realtime`,
//! `--next` names another track half way through (its title, artist and
//! album, and with `@SECONDS` its length, as a new `progress:`).

use std::net::ToSocketAddrs;
use std::time::Duration;

use evo_airplay::sender::{parse_frames, Reply, Sender};

fn step(name: &str, reply: &Reply) -> std::io::Result<()> {
    println!("{name:<28} {}", reply.status);
    if reply.is_ok() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("{name} failed")))
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!(
            "usage: airplay_sender HOST PORT FRAMES [--password PW] [--pause] [--seek]"
        );
        std::process::exit(2);
    }
    let flag = |name: &str| args.iter().any(|a| a == name);
    let password = args
        .iter()
        .position(|a| a == "--password")
        .and_then(|i| args.get(i + 1))
        .map_or("3939", String::as_str);
    let addr = format!("{}:{}", args[1], args[2])
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::other("no address"))?;
    let value = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
    };
    let loops: usize =
        value("--loop").and_then(|v| v.parse().ok()).unwrap_or(1);
    let hold: Option<f64> = value("--hold").and_then(|v| v.parse().ok());
    let raw = std::fs::read(&args[3])?;
    let frames = parse_frames(&raw);

    let mut sender = Sender::connect(addr, password).await?;
    println!("{:<28} paired", "pair-setup");
    if let Some((id, remote)) = value("--dacp").and_then(|v| v.split_once('/'))
    {
        sender.set_remote(id, remote);
        println!("{:<28} {id}/{remote}", "remote control");
    }
    sender.fp_setup().await?;
    step("SETUP 1", &sender.setup_event().await?)?;
    let key = [0x5au8; 32];
    let realtime = flag("--realtime");
    let progress = value("--progress").and_then(|v| {
        let (a, b) = v.split_once('/')?;
        Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?))
    });
    if let (true, Some((elapsed, total))) = (realtime, progress) {
        // a realtime sender says where the track starts and ends, on the
        // timeline its packets will carry, and then sets the stream up
        let first = evo_airplay::sender::REALTIME_FIRST_TIMESTAMP;
        step(
            "progress",
            &sender
                .set_progress(
                    first,
                    first + elapsed * 44_100,
                    first + total * 44_100,
                )
                .await?,
        )?;
    }
    let (reply, ports) = if realtime {
        sender.setup_realtime(&key).await?
    } else {
        sender.setup_stream(103, &key).await?
    };
    step(
        if realtime {
            "SETUP 2 (realtime)"
        } else {
            "SETUP 2 (buffered)"
        },
        &reply,
    )?;
    let ports =
        ports.ok_or_else(|| std::io::Error::other("no stream ports"))?;
    step("RECORD", &sender.record().await?)?;
    if let Some(db) = value("--volume").and_then(|v| v.parse::<f32>().ok()) {
        step("volume", &sender.set_volume(db).await?)?;
    }
    if let Some(meta) = value("--meta") {
        let mut parts = meta.splitn(3, '|');
        let (title, artist, album) = (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        );
        step(
            "metadata",
            &sender.set_metadata(title, artist, album).await?,
        )?;
    }
    if let (false, Some((elapsed, total))) = (realtime, progress) {
        step(
            "progress",
            &sender
                .set_progress(0, elapsed * 44_100, total * 44_100)
                .await?,
        )?;
    }
    if let Some(file) = value("--artwork") {
        let image = std::fs::read(file)?;
        let kind = if file.ends_with(".png") {
            "image/png"
        } else {
            "image/jpeg"
        };
        step("artwork", &sender.set_artwork(kind, &image).await?)?;
    }
    let frames_per_packet = if realtime { 352.0 } else { 1024.0 };
    let mut data = None;
    if realtime {
        let mut channel = sender.open_realtime(ports, &key).await?;
        // a realtime sender sends as the audio plays: one packet every 352
        // frames of 44.1 kHz
        let mut tick = tokio::time::interval(Duration::from_micros(7_980));
        let total = frames.len() * loops;
        let mut sent = 0usize;
        for _ in 0..loops {
            for frame in &frames {
                tick.tick().await;
                channel.send_frame(frame).await?;
                sent += 1;
                if let (Some(next), true) = (value("--next"), sent == total / 2)
                {
                    let (names, length) = match next.split_once('@') {
                        Some((names, secs)) => {
                            (names, secs.parse::<u32>().ok())
                        }
                        None => (next.as_str(), None),
                    };
                    let mut parts = names.splitn(3, '|');
                    let (title, artist, album) = (
                        parts.next().unwrap_or_default(),
                        parts.next().unwrap_or_default(),
                        parts.next().unwrap_or_default(),
                    );
                    step(
                        "next track",
                        &sender.set_metadata(title, artist, album).await?,
                    )?;
                    if let Some(secs) = length {
                        let start = channel.next_timestamp();
                        step(
                            "next progress",
                            &sender
                                .set_progress(
                                    start,
                                    start,
                                    start + secs * 44_100,
                                )
                                .await?,
                        )?;
                    }
                }
                if flag("--flush") && sent == total / 3 {
                    let reply = sender
                        .flush(channel.next_seq(), channel.next_timestamp())
                        .await?;
                    step("FLUSH", &reply)?;
                }
            }
        }
    } else {
        let mut channel = sender.open_data(ports, &key).await?;
        for _ in 0..loops {
            for frame in &frames {
                channel.send_frame(frame).await?;
            }
        }
        data = Some(channel);
    }
    println!("{:<28} {} frames", "sent", frames.len() * loops);
    if !realtime {
        step("SETRATEANCHORTIME 1", &sender.set_rate(1, 1_000_000).await?)?;
    }

    let seconds =
        frames.len() as f64 * loops as f64 * frames_per_packet / 44_100.0;
    if let Some(hold) = hold {
        let started = std::time::Instant::now();
        while started.elapsed().as_secs_f64() < hold {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if sender.is_closed().await {
                println!(
                    "receiver closed the connection at {:.1}s",
                    started.elapsed().as_secs_f64()
                );
                std::process::exit(3);
            }
        }
    } else if flag("--pause") {
        tokio::time::sleep(Duration::from_secs(2)).await;
        step("pause", &sender.set_rate(0, 1_000_000).await?)?;
        tokio::time::sleep(Duration::from_secs(3)).await;
        step("resume", &sender.set_rate(1, 1_000_000).await?)?;
        tokio::time::sleep(Duration::from_secs_f64(seconds - 2.0 + 1.5)).await;
    } else if flag("--seek") {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let half = data.as_ref().map_or(0, |d| u64::from(d.next_seq())) / 2;
        step("FLUSHBUFFERED", &sender.flush_until(half).await?)?;
        tokio::time::sleep(Duration::from_secs_f64(seconds / 2.0 + 1.5)).await;
    } else {
        tokio::time::sleep(Duration::from_secs_f64(seconds + 1.5)).await;
    }
    if flag("--no-teardown") {
        println!("{:<28} left without saying goodbye", "done");
        return Ok(());
    }
    step("TEARDOWN", &sender.teardown().await?)
}
