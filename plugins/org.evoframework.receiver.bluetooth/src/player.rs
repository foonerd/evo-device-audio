// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The only code in the sink that touches the player.
//!
//! What a phone streams plays through the local player as one queue item that
//! the sink adds and removes itself, with `audio.playback` verbs sent to the
//! `playback.mpd` plugin by peer dispatch. This module never speaks to MPD
//! itself, and the sink holds no copy of what is playing.
//!
//! The verbs name a capture from the player's closed table (`bluetooth`); the
//! sink never supplies a device or a URI.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use evo_plugin_sdk::contract::shelf_dispatch::{
    ShelfDispatchError, ShelfRequestDispatcher,
};
use serde_json::{json, Value};

/// The shelf the verbs live on.
pub const PLAYBACK_SHELF: &str = "audio.playback";

/// The capture the player knows this sink by.
pub const CAPTURE: &str = "bluetooth";

/// Longest title or artist the player takes, in characters.
pub const TAG_CHARS: usize = 256;

/// How long one player call may take before the player is called unavailable.
pub const CALL_BUDGET: Duration = Duration::from_secs(5);

/// What the capture is called on the glass. Until the phone says what it is
/// playing the title is the source and the artist is the device that is
/// playing; once it does, they are the phone's own words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tags {
    /// Track title.
    pub title: Option<String>,
    /// Track artist.
    pub artist: Option<String>,
    /// Album.
    pub album: Option<String>,
}

impl Tags {
    /// The tags for a stream from the device called `device`.
    pub fn for_device(device: &str) -> Tags {
        Tags {
            title: Some("Bluetooth".to_string()),
            artist: tidy(device),
            album: None,
        }
    }

    /// The tags for what the phone says it is playing; the device's own
    /// tags while it says no title.
    pub fn for_track(track: &crate::bluez::TrackInfo, device: &str) -> Tags {
        match track.title.as_deref().and_then(tidy) {
            Some(title) => Tags {
                title: Some(title),
                artist: track.artist.as_deref().and_then(tidy),
                album: track.album.as_deref().and_then(tidy),
            },
            None => Tags::for_device(device),
        }
    }

    fn payload(&self) -> Value {
        let mut body = json!({ "v": 1, "capture": CAPTURE });
        for (key, value) in [
            ("title", &self.title),
            ("artist", &self.artist),
            ("album", &self.album),
        ] {
            if let Some(value) = value {
                body[key] = Value::String(value.clone());
            }
        }
        body
    }
}

/// A device name as a tag: control characters dropped, the ends trimmed,
/// anything longer than the player takes cut, and an empty name no tag.
fn tidy(text: &str) -> Option<String> {
    let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }
    Some(cleaned.chars().take(TAG_CHARS).collect())
}

/// Why a player call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlayerError {
    /// Nothing is writing to the capture, so the player will not play it.
    #[error("nothing is writing to the capture")]
    Idle,
    /// Another capture is playing: the player plays one at a time.
    #[error("another capture is playing")]
    Busy,
    /// The capture is not in the player's queue: the operator ended it.
    #[error("the capture is not in the player")]
    Absent,
    /// The player cannot be reached right now.
    #[error("player unavailable: {0}")]
    Unavailable(String),
    /// The player refused the request.
    #[error("player refused: {0}")]
    Refused(String),
}

/// What the sink needs from the player.
#[async_trait]
pub trait Player: Send + Sync {
    /// Put the capture at the end of the queue, tag it and play it.
    async fn play_capture(&self, tags: &Tags) -> Result<(), PlayerError>;
    /// Replace the capture's tags. Refused with [`PlayerError::Absent`] when
    /// the capture is no longer in the queue.
    async fn set_capture_tags(&self, tags: &Tags) -> Result<(), PlayerError>;
    /// Take the capture out of the queue. Succeeds when it is not there.
    async fn end_capture(&self) -> Result<(), PlayerError>;
    /// Set the player's volume, 0 to 100.
    async fn set_volume(&self, percent: u8) -> Result<(), PlayerError>;
    /// Tell the player how far into its track the phone is and how long the
    /// track is, both in milliseconds, so the capture shows them. Refused
    /// with [`PlayerError::Absent`] when the capture is no longer in the
    /// queue.
    async fn set_capture_progress(
        &self,
        elapsed_ms: u64,
        duration_ms: u64,
    ) -> Result<(), PlayerError>;
}

/// The player when none is wired: every call is `Unavailable`, so a stream is
/// left unacquired rather than accepted and silenced.
pub struct NoPlayer;

fn none() -> PlayerError {
    PlayerError::Unavailable("no player is wired to this sink".into())
}

#[async_trait]
impl Player for NoPlayer {
    async fn play_capture(&self, _: &Tags) -> Result<(), PlayerError> {
        Err(none())
    }
    async fn set_capture_tags(&self, _: &Tags) -> Result<(), PlayerError> {
        Err(none())
    }
    async fn end_capture(&self) -> Result<(), PlayerError> {
        Err(none())
    }
    async fn set_volume(&self, _: u8) -> Result<(), PlayerError> {
        Err(none())
    }
    async fn set_capture_progress(
        &self,
        _: u64,
        _: u64,
    ) -> Result<(), PlayerError> {
        Err(none())
    }
}

/// The real player: `audio.playback` verbs by peer dispatch.
pub struct PeerPlayer {
    dispatcher: Arc<dyn ShelfRequestDispatcher>,
}

impl PeerPlayer {
    /// Wrap the load context's dispatcher.
    pub fn new(dispatcher: Arc<dyn ShelfRequestDispatcher>) -> Self {
        Self { dispatcher }
    }

    async fn call(&self, verb: &str, body: Value) -> Result<(), PlayerError> {
        let payload = serde_json::to_vec(&body)
            .map_err(|e| PlayerError::Refused(format!("encode {verb}: {e}")))?;
        let sent =
            self.dispatcher
                .dispatch(PLAYBACK_SHELF, verb, payload, None);
        match tokio::time::timeout(CALL_BUDGET, sent).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(map_dispatch_error(verb, e)),
            Err(_) => Err(PlayerError::Unavailable(format!(
                "{verb}: no answer within {} s",
                CALL_BUDGET.as_secs()
            ))),
        }
    }
}

/// Sort a dispatch failure into what the sink can do about it. The player
/// says why in words; the three the sink acts on are matched.
///
/// The words survive the hop between plugins but their class does not: a
/// refusal the player makes as transient reaches the caller as a permanent
/// error whose text still ends in the player's own word ("permanent error:
/// shelf_dispatch: permanent error: plugin error: permanent error: transient
/// error: capture_absent", read off a real device). So the words are looked
/// for in the whole message, whatever the variant calls it.
pub fn map_dispatch_error(verb: &str, e: ShelfDispatchError) -> PlayerError {
    let text = e.to_string();
    if text.contains("capture_idle") {
        return PlayerError::Idle;
    }
    if text.contains("capture_busy") {
        return PlayerError::Busy;
    }
    if text.contains("capture_absent") {
        return PlayerError::Absent;
    }
    match e {
        ShelfDispatchError::Transient { detail }
        | ShelfDispatchError::SubstrateFailure { detail } => {
            PlayerError::Unavailable(format!("{verb}: {detail}"))
        }
        ShelfDispatchError::DeadlineExceeded { budget_ms } => {
            PlayerError::Unavailable(format!(
                "{verb}: over the {budget_ms} ms budget"
            ))
        }
        ShelfDispatchError::NoPluginOnShelf { shelf } => {
            PlayerError::Unavailable(format!(
                "{verb}: no plugin on shelf {shelf}"
            ))
        }
        other => PlayerError::Refused(format!("{verb}: {other}")),
    }
}

#[async_trait]
impl Player for PeerPlayer {
    async fn play_capture(&self, tags: &Tags) -> Result<(), PlayerError> {
        self.call("play_capture", tags.payload()).await
    }
    async fn set_capture_tags(&self, tags: &Tags) -> Result<(), PlayerError> {
        self.call("set_capture_tags", tags.payload()).await
    }
    async fn end_capture(&self) -> Result<(), PlayerError> {
        self.call("end_capture", json!({ "v": 1, "capture": CAPTURE }))
            .await
    }
    async fn set_volume(&self, percent: u8) -> Result<(), PlayerError> {
        self.call("set_volume", json!({ "v": 1, "volume": percent.min(100) }))
            .await
    }
    async fn set_capture_progress(
        &self,
        elapsed_ms: u64,
        duration_ms: u64,
    ) -> Result<(), PlayerError> {
        self.call(
            "set_capture_progress",
            json!({
                "v": 1,
                "capture": CAPTURE,
                "elapsed_ms": elapsed_ms,
                "duration_ms": duration_ms,
            }),
        )
        .await
    }
}

/// A recording player for the sink's tests.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex;

    /// One call the sink made.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Call {
        Play(Tags),
        Tags(Tags),
        End,
        Volume(u8),
        Progress(u64, u64),
    }

    /// Records every call; each verb can be told to fail.
    #[derive(Default)]
    pub struct FakePlayer {
        pub calls: Mutex<Vec<Call>>,
        pub play_error: Mutex<Option<PlayerError>>,
        pub tags_error: Mutex<Option<PlayerError>>,
        pub end_error: Mutex<Option<PlayerError>>,
        /// When set, `play_capture` never answers.
        pub hang_play: std::sync::atomic::AtomicBool,
        /// Answers for the next tag calls, one each, before `tags_error`
        /// applies.
        pub tags_script: Mutex<std::collections::VecDeque<Option<PlayerError>>>,
        /// The same for `play_capture`.
        pub play_script: Mutex<std::collections::VecDeque<Option<PlayerError>>>,
    }

    impl FakePlayer {
        pub fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }
        pub fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
        pub fn count(&self, wanted: impl Fn(&Call) -> bool) -> usize {
            self.calls().iter().filter(|c| wanted(c)).count()
        }
        fn record(&self, call: Call) {
            self.calls.lock().unwrap().push(call);
        }
    }

    #[async_trait]
    impl Player for FakePlayer {
        async fn play_capture(&self, tags: &Tags) -> Result<(), PlayerError> {
            self.record(Call::Play(tags.clone()));
            if self.hang_play.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if let Some(next) = self.play_script.lock().unwrap().pop_front() {
                return match next {
                    Some(e) => Err(e),
                    None => Ok(()),
                };
            }
            match self.play_error.lock().unwrap().clone() {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        async fn set_capture_tags(
            &self,
            tags: &Tags,
        ) -> Result<(), PlayerError> {
            self.record(Call::Tags(tags.clone()));
            if let Some(next) = self.tags_script.lock().unwrap().pop_front() {
                return match next {
                    Some(e) => Err(e),
                    None => Ok(()),
                };
            }
            match self.tags_error.lock().unwrap().clone() {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        async fn end_capture(&self) -> Result<(), PlayerError> {
            self.record(Call::End);
            match self.end_error.lock().unwrap().clone() {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        async fn set_volume(&self, percent: u8) -> Result<(), PlayerError> {
            self.record(Call::Volume(percent));
            Ok(())
        }
        async fn set_capture_progress(
            &self,
            elapsed_ms: u64,
            duration_ms: u64,
        ) -> Result<(), PlayerError> {
            self.record(Call::Progress(elapsed_ms, duration_ms));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Records what was dispatched and answers as told.
    struct Recorder {
        sent: Mutex<Vec<(String, String, Value)>>,
        answer: Mutex<Option<ShelfDispatchError>>,
    }

    impl Recorder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                sent: Mutex::new(Vec::new()),
                answer: Mutex::new(None),
            })
        }
    }

    impl ShelfRequestDispatcher for Recorder {
        fn dispatch<'a>(
            &'a self,
            shelf: &'a str,
            request_type: &'a str,
            payload: Vec<u8>,
            _instance_id: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<u8>, ShelfDispatchError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.sent.lock().unwrap().push((
                    shelf.to_string(),
                    request_type.to_string(),
                    serde_json::from_slice(&payload).unwrap(),
                ));
                match self.answer.lock().unwrap().take() {
                    Some(e) => Err(e),
                    None => Ok(b"{}".to_vec()),
                }
            })
        }
    }

    #[test]
    fn a_track_the_phone_names_is_its_own_words_and_none_of_ours() {
        use crate::bluez::TrackInfo;
        let t = TrackInfo {
            title: Some("  Song \u{7} ".into()),
            artist: Some("Band".into()),
            album: Some("LP".into()),
            ..TrackInfo::default()
        };
        assert_eq!(
            Tags::for_track(&t, "My phone"),
            Tags {
                title: Some("Song".into()),
                artist: Some("Band".into()),
                album: Some("LP".into()),
            }
        );
        // no title: the device's own tags, whatever else it said
        let t = TrackInfo {
            artist: Some("Band".into()),
            ..TrackInfo::default()
        };
        assert_eq!(
            Tags::for_track(&t, "My phone"),
            Tags::for_device("My phone")
        );
        assert_eq!(
            Tags::for_track(&TrackInfo::default(), "My phone"),
            Tags::for_device("My phone")
        );
    }

    #[tokio::test]
    async fn the_volume_goes_to_the_player_as_a_percentage_and_no_more() {
        let rec = Recorder::new();
        let player = PeerPlayer::new(rec.clone());
        player.set_volume(50).await.unwrap();
        player.set_volume(250).await.unwrap();
        let sent = rec.sent.lock().unwrap().clone();
        assert_eq!(sent[0].0, "audio.playback");
        assert_eq!(sent[0].1, "set_volume");
        assert_eq!(sent[0].2, json!({ "v": 1, "volume": 50 }));
        assert_eq!(sent[1].2, json!({ "v": 1, "volume": 100 }));
    }

    #[tokio::test]
    async fn the_album_goes_to_the_player_only_when_there_is_one() {
        let rec = Recorder::new();
        let player = PeerPlayer::new(rec.clone());
        player
            .set_capture_tags(&Tags {
                title: Some("T".into()),
                artist: None,
                album: Some("A".into()),
            })
            .await
            .unwrap();
        player
            .set_capture_tags(&Tags::for_device("Phone"))
            .await
            .unwrap();
        let sent = rec.sent.lock().unwrap().clone();
        assert_eq!(
            sent[0].2,
            json!({ "v": 1, "capture": "bluetooth", "title": "T", "album": "A" })
        );
        assert!(sent[1].2.get("album").is_none(), "{}", sent[1].2);
    }

    #[tokio::test]
    async fn the_verbs_name_the_capture_and_nothing_else() {
        let rec = Recorder::new();
        let player = PeerPlayer::new(rec.clone());
        player
            .play_capture(&Tags::for_device("My phone"))
            .await
            .unwrap();
        player
            .set_capture_tags(&Tags::for_device("My phone"))
            .await
            .unwrap();
        player.end_capture().await.unwrap();
        let sent = rec.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 3);
        for (shelf, _, body) in &sent {
            assert_eq!(shelf, "audio.playback");
            assert_eq!(body["capture"], "bluetooth");
            assert_eq!(body["v"], 1);
            for key in body.as_object().unwrap().keys() {
                assert!(
                    ["v", "capture", "title", "artist"].contains(&key.as_str()),
                    "{key}"
                );
            }
        }
        assert_eq!(sent[0].1, "play_capture");
        assert_eq!(sent[0].2["title"], "Bluetooth");
        assert_eq!(sent[0].2["artist"], "My phone");
        assert_eq!(sent[2].1, "end_capture");
    }

    #[tokio::test]
    async fn the_player_refusals_the_sink_acts_on_are_told_apart() {
        for (detail, want) in [
            ("capture_idle", PlayerError::Idle),
            ("capture_busy: airplay is playing", PlayerError::Busy),
            ("capture_absent", PlayerError::Absent),
        ] {
            let e = map_dispatch_error(
                "v",
                ShelfDispatchError::Transient {
                    detail: detail.into(),
                },
            );
            assert_eq!(e, want, "{detail}");
        }
        assert!(matches!(
            map_dispatch_error(
                "v",
                ShelfDispatchError::Transient {
                    detail: "mpd is restarting".into()
                }
            ),
            PlayerError::Unavailable(_)
        ));
        // as a real device delivers them: the class is lost, the words are not
        for (detail, want) in [
            (
                "shelf_dispatch: permanent error: plugin error: permanent error: transient error: capture_absent",
                PlayerError::Absent,
            ),
            (
                "shelf_dispatch: permanent error: plugin error: permanent error: transient error: capture_busy: airplay is playing",
                PlayerError::Busy,
            ),
            (
                "shelf_dispatch: permanent error: plugin error: permanent error: transient error: capture_idle",
                PlayerError::Idle,
            ),
        ] {
            let e = map_dispatch_error(
                "v",
                ShelfDispatchError::Permanent {
                    detail: detail.into(),
                },
            );
            assert_eq!(e, want, "{detail}");
        }
        assert!(matches!(
            map_dispatch_error(
                "v",
                ShelfDispatchError::Permanent {
                    detail: "MPD rejected command".into()
                }
            ),
            PlayerError::Refused(_)
        ));
        assert!(matches!(
            map_dispatch_error(
                "v",
                ShelfDispatchError::NoPluginOnShelf {
                    shelf: "audio.playback".into()
                }
            ),
            PlayerError::Unavailable(_)
        ));
    }

    #[test]
    fn a_device_name_becomes_a_clean_bounded_tag() {
        assert_eq!(
            Tags::for_device("  Pixel 9\n").artist.as_deref(),
            Some("Pixel 9")
        );
        assert_eq!(Tags::for_device("").artist, None);
        assert_eq!(Tags::for_device(" \t ").artist, None);
        assert_eq!(
            Tags::for_device(&"x".repeat(1000))
                .artist
                .unwrap()
                .chars()
                .count(),
            TAG_CHARS
        );
        assert!(!Tags::for_device("a\u{0}b\u{7}c")
            .artist
            .unwrap()
            .chars()
            .any(char::is_control));
    }

    #[tokio::test]
    async fn no_player_means_every_call_is_unavailable() {
        let p = NoPlayer;
        assert!(matches!(
            p.play_capture(&Tags::default()).await,
            Err(PlayerError::Unavailable(_))
        ));
        assert!(matches!(
            p.end_capture().await,
            Err(PlayerError::Unavailable(_))
        ));
    }
}
