//! Wire types shared by every peer. See `docs/PROTOCOL.md`.

use serde::{Deserialize, Serialize};

/// Milliseconds on the leader's clock ("host time").
pub type HostMs = i64;
/// Milliseconds on a peer's own clock.
pub type LocalMs = i64;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PeerId(pub String);

/// Canonical, extractor-specific id (e.g. `youtube:dQw4w9WgXcQ`). Also the cache key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TrackId(pub String);

/// A track already resolved by the requesting peer (e.g. via `yt-dlp --dump-json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRef {
    pub id: TrackId,
    pub url: String,
    pub title: String,
    /// Needed for the leader to auto-advance. `None` means "play until skipped".
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    pub track: TrackRef,
    pub added_by: PeerId,
}

/// Where playback is: at host time `at` the track is at `position_ms`.
///
/// - Not paused and `now >= at`: position = `position_ms + (now - at)`.
/// - Paused, or `now < at` (scheduled start/resume): hold at `position_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub at: HostMs,
    pub position_ms: i64,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowPlaying {
    pub item: QueueItem,
    /// `None` while waiting for peers to finish downloading.
    pub anchor: Option<Anchor>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueState {
    /// Bumped by the leader on every change; peers drop older states.
    pub version: u64,
    pub now_playing: Option<NowPlaying>,
    pub upcoming: Vec<QueueItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    /// Peer -> leader: say something. Leader -> all: relayed with the real sender in `from`.
    Chat {
        from: PeerId,
        text: String,
    },
    /// Peer -> leader: append a resolved track to the queue.
    Add {
        track: TrackRef,
    },
    Skip,
    Pause,
    Resume,
    /// Peer -> leader: this track is downloaded and playable here.
    Ready {
        track: TrackId,
    },
    /// Peer -> leader: clock sync request, `sent_at` on the peer's clock.
    Ping {
        sent_at: LocalMs,
    },
    /// Leader -> peer: echo of `sent_at` plus the leader's clock when it answered.
    Pong {
        sent_at: LocalMs,
        host_time: HostMs,
    },
    /// Leader -> peer(s): the authoritative queue.
    Queue(QueueState),
    /// Joiner -> host, first frame on a connection: the display name it would like.
    Hello {
        name: String,
    },
    /// Host -> joiner, reply to `hello`: the unique id the host assigned.
    Welcome {
        you: PeerId,
    },
    /// Leader -> all: who is in the room, sent on every join and leave.
    Roster {
        peers: Vec<PeerId>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_message_roundtrips_through_json() {
        let item = QueueItem {
            track: TrackRef {
                id: TrackId("youtube:abc".into()),
                url: "https://youtu.be/abc".into(),
                title: "A song".into(),
                duration_ms: Some(180_000),
            },
            added_by: PeerId("ana".into()),
        };
        let msg = Message::Queue(QueueState {
            version: 3,
            now_playing: Some(NowPlaying {
                item: item.clone(),
                anchor: Some(Anchor {
                    at: 1_000,
                    position_ms: 0,
                    paused: false,
                }),
            }),
            upcoming: vec![item],
        });
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"queue""#));
        assert_eq!(serde_json::from_str::<Message>(&json).unwrap(), msg);
    }
}
