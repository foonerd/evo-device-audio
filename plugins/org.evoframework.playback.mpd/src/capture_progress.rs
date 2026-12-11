// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! How far into its track a live capture's sender says it is.
//!
//! MPD plays a capture as one endless item: its own elapsed time is the
//! time the stream has run and it has no duration. A sender that knows the
//! track (a phone over AVRCP) tells the player how far in it is and how
//! long the track is, and while that capture is the current song the
//! player shows those two numbers instead.
//!
//! One capture plays at a time and every now_playing publisher builds its
//! report from MPD's status in [`PlaybackStateReport::from_mpd`], so the
//! statement lives in one place for the whole plugin process and is read
//! where the report is built. It is a statement and nothing more: it is
//! dropped when the capture is played again or ended, or when the sender
//! names another track (a title that differs from the one the capture has),
//! and ignored once the sender has not repeated it for [`STALE_AFTER`].
//!
//! [`PlaybackStateReport::from_mpd`]: crate::playback_supervisor::PlaybackStateReport::from_mpd

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a statement is believed without being repeated. The sender
/// repeats it every couple of seconds; a sender that has gone stops.
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(15);

/// The longest track taken (seven days), in milliseconds.
pub(crate) const DURATION_MAX_MS: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy)]
struct Statement {
    /// The capture's device URI: what the current song's path is while the
    /// capture plays.
    uri: &'static str,
    elapsed_ms: u64,
    duration_ms: u64,
    at: Instant,
}

static CURRENT: Mutex<Option<Statement>> = Mutex::new(None);

fn current() -> std::sync::MutexGuard<'static, Option<Statement>> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record where the capture at `uri` is. `elapsed_ms` is held to the track's
/// length. A `duration_ms` of zero or past [`DURATION_MAX_MS`] is not a
/// track: the caller refuses it before it gets here.
pub(crate) fn set(uri: &'static str, elapsed_ms: u64, duration_ms: u64) {
    *current() = Some(Statement {
        uri,
        elapsed_ms: elapsed_ms.min(duration_ms),
        duration_ms,
        at: Instant::now(),
    });
}

/// [`set`] as of an earlier moment, so a test can age a statement.
#[cfg(test)]
pub(crate) fn set_at(
    uri: &'static str,
    elapsed_ms: u64,
    duration_ms: u64,
    at: Instant,
) {
    *current() = Some(Statement {
        uri,
        elapsed_ms: elapsed_ms.min(duration_ms),
        duration_ms,
        at,
    });
}

/// Forget the statement.
pub(crate) fn clear() {
    *current() = None;
}

/// The statement for the song at `file_path`, if there is a fresh one:
/// `(elapsed_ms, duration_ms)`.
pub(crate) fn for_song(file_path: &str) -> Option<(u64, u64)> {
    let s = (*current())?;
    (s.uri == file_path && s.at.elapsed() <= STALE_AFTER)
        .then_some((s.elapsed_ms, s.duration_ms))
}

/// Serialises the tests that touch the one statement. Async tests take it
/// with `lock().await` and keep it for the length of the test; the
/// synchronous ones with `blocking_lock()`.
#[cfg(test)]
pub(crate) static TEST_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "alsa://hw:Loopback,1,5?format=44100:16:2";

    #[test]
    fn a_statement_is_read_back_for_its_own_capture_only() {
        let _g = TEST_LOCK.blocking_lock();
        clear();
        assert_eq!(for_song(URI), None);
        set(URI, 60_000, 200_000);
        assert_eq!(for_song(URI), Some((60_000, 200_000)));
        assert_eq!(for_song("a/1.flac"), None);
        assert_eq!(for_song("alsa://hw:Loopback,1,4?format=44100:16:2"), None);
        clear();
        assert_eq!(for_song(URI), None);
    }

    #[test]
    fn the_position_is_held_to_the_length() {
        let _g = TEST_LOCK.blocking_lock();
        set(URI, 900_000, 200_000);
        assert_eq!(for_song(URI), Some((200_000, 200_000)));
        clear();
    }

    #[test]
    fn a_sender_that_has_gone_quiet_is_no_longer_believed() {
        let _g = TEST_LOCK.blocking_lock();
        let now = Instant::now();
        set_at(
            URI,
            1_000,
            5_000,
            now - STALE_AFTER + Duration::from_secs(1),
        );
        assert_eq!(for_song(URI), Some((1_000, 5_000)));
        set_at(
            URI,
            1_000,
            5_000,
            now - STALE_AFTER - Duration::from_secs(1),
        );
        assert_eq!(for_song(URI), None);
        clear();
    }

    #[test]
    fn a_new_statement_replaces_the_old() {
        let _g = TEST_LOCK.blocking_lock();
        set(URI, 1_000, 5_000);
        set(URI, 2_000, 6_000);
        assert_eq!(for_song(URI), Some((2_000, 6_000)));
        clear();
    }
}
