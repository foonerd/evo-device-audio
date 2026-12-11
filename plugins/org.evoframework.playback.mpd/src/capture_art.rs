// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The cover a live capture's sender supplied.
//!
//! A sender that has a picture for its track (an Apple device over AirPlay)
//! hands it to its receiver, which puts it in the framework's content-
//! addressed asset cache and names the player its hash. While that capture
//! is the current song the player shows `/api/v1/audio/artwork/<hash>` as the
//! track's artwork, in place of the lookup by artist and album. The hash is a
//! statement and nothing more: it is dropped when the capture is played again
//! or ended, and a restatement of the capture's tags without it takes it
//! away.
//!
//! As with [`crate::capture_progress`] there is one capture at a time and
//! every now_playing publisher renders from MPD's current song, so the
//! statement lives in one place for the plugin process and is read where the
//! artwork URL is made.

use std::sync::Mutex;

#[derive(Debug, Clone)]
struct Cover {
    /// The capture's device URI: what the current song's path is while the
    /// capture plays.
    uri: &'static str,
    hash: String,
}

static CURRENT: Mutex<Option<Cover>> = Mutex::new(None);

fn current() -> std::sync::MutexGuard<'static, Option<Cover>> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `text` is a content hash: 64 lowercase hexadecimal digits.
pub(crate) fn is_hash(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Record the cover of the capture at `uri`; `None` takes it away.
pub(crate) fn set(uri: &'static str, hash: Option<&str>) {
    *current() = hash.map(|h| Cover {
        uri,
        hash: h.to_string(),
    });
}

/// Forget the cover.
pub(crate) fn clear() {
    *current() = None;
}

/// The artwork URL of the cover of the song at `file_path`, if it is the
/// capture the cover was supplied for.
pub(crate) fn url_for_song(file_path: &str) -> Option<String> {
    let c = current().clone()?;
    (c.uri == file_path).then(|| format!("/api/v1/audio/artwork/{}", c.hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "alsa://hw:Loopback,1,4?format=44100:16:2";
    const HASH: &str =
        "4a73e517c9590079d6266ead9ccde3dacd93dc7fbf905aa5bb95cfa0f30f7d60";

    #[test]
    fn a_hash_is_64_lowercase_hex_digits_and_nothing_else() {
        assert!(is_hash(HASH));
        for bad in [
            "",
            &HASH[..63],
            &format!("{HASH}0"),
            &HASH.to_uppercase(),
            &format!("{}g", &HASH[..63]),
            &format!("../{}", &HASH[3..]),
            &format!("{}/", &HASH[..63]),
        ] {
            assert!(!is_hash(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_cover_is_the_one_capture_and_forgotten_when_cleared() {
        let _g = crate::capture_progress::TEST_LOCK.blocking_lock();
        clear();
        assert_eq!(url_for_song(URI), None);
        set(URI, Some(HASH));
        assert_eq!(
            url_for_song(URI),
            Some(format!("/api/v1/audio/artwork/{HASH}"))
        );
        assert_eq!(url_for_song("a/1.flac"), None);
        assert_eq!(
            url_for_song("alsa://hw:Loopback,1,5?format=44100:16:2"),
            None
        );
        set(URI, None);
        assert_eq!(url_for_song(URI), None);
        set(URI, Some(HASH));
        clear();
        assert_eq!(url_for_song(URI), None);
    }
}
