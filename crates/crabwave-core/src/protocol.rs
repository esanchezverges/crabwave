//! Wire types shared by every peer. See `docs/PROTOCOL.md`.

use serde::{Deserialize, Serialize};

/// Milliseconds on the leader's clock ("host time").
pub type HostMs = i64;
/// Milliseconds on a peer's own clock.
pub type LocalMs = i64;

/// Largest frame body on the wire. Every message, including a full [`QueueState`], must fit.
pub const MAX_FRAME: usize = 64 * 1024;
/// Tracks waiting after the current one. With the per-field limits below, a full queue
/// stays under [`MAX_FRAME`] (checked by a test).
pub const MAX_UPCOMING: usize = 32;
/// [`TrackId`]: printable ASCII, at most this many bytes.
pub const MAX_TRACK_ID: usize = 64;
/// [`TrackRef::url`]: printable ASCII, at most this many bytes.
pub const MAX_URL: usize = 512;
/// [`TrackRef::title`]: truncated to this many characters.
pub const MAX_TITLE_CHARS: usize = 100;
/// [`TrackRef::duration_ms`]: tracks must have a duration, at most this long (live streams
/// and endless tracks would never finish downloading). The hard ceiling every peer checks,
/// whatever the room's own [`QueueState::max_track_ms`] says: a host can't make its
/// members download more than this.
pub const MAX_TRACK_MS: i64 = 12 * 60 * 60 * 1000;
/// A room's track length limit ([`QueueState::max_track_ms`]) unless the host sets one.
pub const DEFAULT_ROOM_MAX_TRACK_MS: i64 = 3 * 60 * 60 * 1000;
/// The shortest track length limit a host may set.
pub const MIN_ROOM_MAX_TRACK_MS: i64 = 60 * 1000;
/// The limit of hosts from before rooms had their own (crabwave 0.2.0, 0.2.1-rc2), whose
/// queues have no `max_track_ms`.
pub const LEGACY_ROOM_MAX_TRACK_MS: i64 = 30 * 60 * 1000;
/// People in a room, the host included. The host turns away joiners beyond this, so a
/// [`Message::Roster`] or [`Message::Readiness`] always fits in a frame (checked by a test).
pub const MAX_PEERS: usize = 64;

/// Characters that must never reach a terminal from another peer: control characters
/// (escape sequences, newlines) and invisible formatting characters (bidi overrides,
/// zero-width characters) that make text look different from what it is.
pub fn is_unsafe_display_char(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' | '\u{070F}'
            | '\u{0890}'..='\u{0891}' | '\u{08E2}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}' | '\u{110BD}' | '\u{110CD}' | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}')
}

/// `text` without [unsafe characters](is_unsafe_display_char), cut to `max_chars`.
pub fn sanitize_display(text: &str, max_chars: usize) -> String {
    text.chars()
        .filter(|&c| !is_unsafe_display_char(c))
        .take(max_chars)
        .collect()
}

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
    /// Needed for the leader to auto-advance. Required by [`TrackRef::validated`]
    /// (`None` is a live stream).
    pub duration_ms: Option<i64>,
}

impl TrackRef {
    /// Checks a track received from a peer: `None` unless [`TrackRef::is_acceptable`]. The
    /// title is [sanitized](sanitize_display) and truncated.
    pub fn validated(self) -> Option<TrackRef> {
        if !self.is_acceptable() {
            return None;
        }
        Some(TrackRef {
            title: sanitize_display(&self.title, MAX_TITLE_CHARS),
            ..self
        })
    }

    /// Whether any room may queue (and every peer download) this track: id and url printable
    /// ASCII of bounded length, the id from an [allowed extractor](crate::link::is_allowed_id),
    /// the url an [allowed link](crate::link), and a duration of
    /// 1 ms to [`MAX_TRACK_MS`]. The title isn't checked: it is sanitized wherever shown.
    /// A room may also have a lower length limit: see [`TrackRef::fits`].
    pub fn is_acceptable(&self) -> bool {
        let ascii_field = |s: &str, max: usize| {
            !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_graphic())
        };
        ascii_field(&self.id.0, MAX_TRACK_ID)
            && crate::link::is_allowed_id(&self.id.0)
            && ascii_field(&self.url, MAX_URL)
            && crate::link::is_allowed(&self.url)
            && self
                .duration_ms
                .is_some_and(|d| (1..=MAX_TRACK_MS).contains(&d))
    }

    /// Whether the track is at most `max_ms` long (a room's limit). `false` without a
    /// duration.
    pub fn fits(&self, max_ms: i64) -> bool {
        self.duration_ms.is_some_and(|d| d <= max_ms)
    }
}

/// A track length for people: `45 min`, `3 h`, `1 h 30 min`, rounded down to whole minutes
/// (seconds below one minute).
pub fn format_length(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    match (minutes / 60, minutes % 60) {
        (0, 0) => format!("{} s", ms.max(0) / 1000),
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueState {
    /// Bumped by the leader on every change; peers drop older states.
    pub version: u64,
    pub now_playing: Option<NowPlaying>,
    pub upcoming: Vec<QueueItem>,
    /// The room's track length limit: the leader refuses longer `add`s. Set by the host
    /// ([`Message::MaxLength`]); [`MIN_ROOM_MAX_TRACK_MS`] to [`MAX_TRACK_MS`]. Tracks queued
    /// before a change stay. Missing from older hosts, which allowed 30 min.
    #[serde(default = "legacy_room_max_track_ms")]
    pub max_track_ms: i64,
}

fn legacy_room_max_track_ms() -> i64 {
    LEGACY_ROOM_MAX_TRACK_MS
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            version: 0,
            now_playing: None,
            upcoming: Vec::new(),
            max_track_ms: DEFAULT_ROOM_MAX_TRACK_MS,
        }
    }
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
    /// Joiner -> host, first frame on a connection: the display name it would like, and the
    /// room secret from the ticket (32 lowercase hex chars), which the host checks.
    Hello {
        name: String,
        secret: String,
    },
    /// Host -> joiner, reply to `hello`: the unique id the host assigned.
    Welcome {
        you: PeerId,
    },
    /// Leader -> all: who is in the room (sorted) and which of them hosts it. Sent on every
    /// join and leave.
    Roster {
        peers: Vec<PeerId>,
        host: PeerId,
    },
    /// Host -> leader: remove `peer` from the room. Ignored from anyone but the host.
    Kick {
        peer: PeerId,
    },
    /// Host -> leader: set the room's track length limit ([`QueueState::max_track_ms`]).
    /// Ignored from anyone but the host, and outside [`MIN_ROOM_MAX_TRACK_MS`] to
    /// [`MAX_TRACK_MS`].
    MaxLength {
        ms: i64,
    },
    /// Leader -> one peer: something the room tells only you (e.g. "slow down"). Display it
    /// sanitized; it changes nothing.
    Notice {
        text: String,
    },
    /// Leader -> all: who has the current track downloaded (sorted). Sent on join and
    /// whenever that set or the current track changes; `track` is `None` when nothing plays.
    Readiness {
        track: Option<TrackId>,
        ready: Vec<PeerId>,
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
            max_track_ms: DEFAULT_ROOM_MAX_TRACK_MS,
        });
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"queue""#));
        assert_eq!(serde_json::from_str::<Message>(&json).unwrap(), msg);
    }

    #[test]
    fn worst_case_full_queue_fits_in_a_frame() {
        // `"` doubles when JSON-escaped; 4-byte chars are the largest non-escaped ones.
        let item = QueueItem {
            track: TrackRef {
                id: TrackId(format!("youtube:{}", "\"".repeat(MAX_TRACK_ID - 8))),
                url: format!("https://youtu.be/{}", "\"".repeat(MAX_URL - 17)),
                title: "🦀".repeat(MAX_TITLE_CHARS),
                duration_ms: Some(MAX_TRACK_MS),
            },
            // Display names: at most 32 chars (crabwave-net), plus a `-NN` suffix.
            added_by: PeerId(format!("{}-99", "🦀".repeat(32))),
        };
        assert_eq!(item.track.clone().validated(), Some(item.track.clone()));
        let msg = Message::Queue(QueueState {
            version: u64::MAX,
            now_playing: Some(NowPlaying {
                item: item.clone(),
                anchor: Some(Anchor {
                    at: i64::MIN,
                    position_ms: i64::MIN,
                    paused: false,
                }),
            }),
            upcoming: vec![item; MAX_UPCOMING],
            max_track_ms: i64::MIN,
        });
        let len = serde_json::to_vec(&msg).unwrap().len();
        assert!(len <= MAX_FRAME, "{len} bytes");
    }

    #[test]
    fn worst_case_full_room_fits_in_a_frame() {
        let name = |i: usize| PeerId(format!("{}\"-{i}", "🦀".repeat(31)));
        let peers: Vec<PeerId> = (0..MAX_PEERS).map(name).collect();
        for msg in [
            Message::Roster {
                peers: peers.clone(),
                host: name(0),
            },
            Message::Readiness {
                track: Some(TrackId("\"".repeat(MAX_TRACK_ID))),
                ready: peers,
            },
        ] {
            let len = serde_json::to_vec(&msg).unwrap().len();
            assert!(len <= MAX_FRAME, "{len} bytes");
        }
    }

    #[test]
    fn tracks_are_validated() {
        let good = TrackRef {
            id: TrackId("youtube:abc".into()),
            url: "https://youtu.be/abc".into(),
            title: "A\u{1b}[2J \u{202E}song".into(),
            duration_ms: Some(1_000),
        };
        assert_eq!(good.clone().validated().unwrap().title, "A[2J song");
        let bad = |f: fn(&mut TrackRef)| {
            let mut t = good.clone();
            f(&mut t);
            t.validated()
        };
        assert!(bad(|t| t.id.0.clear()).is_none());
        assert!(bad(|t| t.id.0 = "a b".into()).is_none());
        assert!(bad(|t| t.id.0 = "x".repeat(MAX_TRACK_ID + 1)).is_none());
        assert!(bad(|t| t.id.0 = "generic:abc".into()).is_none());
        assert!(bad(|t| t.id.0 = "bandcampalbum:1".into()).is_none());
        assert!(bad(|t| t.url = "x".repeat(MAX_URL + 1)).is_none());
        assert!(bad(|t| t.url = "https://youtu.be/\n".into()).is_none());
        // Only allowed links (see `link`).
        assert!(bad(|t| t.url = "https://example.com/a.mp3".into()).is_none());
        assert!(bad(|t| t.url = "http://youtu.be/abc".into()).is_none());
        // A duration is required, and bounded: no live streams or endless tracks.
        assert!(bad(|t| t.duration_ms = None).is_none());
        assert!(bad(|t| t.duration_ms = Some(0)).is_none());
        assert!(bad(|t| t.duration_ms = Some(-5)).is_none());
        assert!(bad(|t| t.duration_ms = Some(MAX_TRACK_MS + 1)).is_none());
        assert!(bad(|t| t.duration_ms = Some(MAX_TRACK_MS)).is_some());
        assert!(bad(|t| t.title = "t".repeat(500)).is_some());
    }

    #[test]
    fn a_queue_from_an_older_host_has_its_30_min_limit() {
        let json = r#"{"type":"queue","version":1,"now_playing":null,"upcoming":[]}"#;
        let Ok(Message::Queue(queue)) = serde_json::from_str(json) else {
            panic!("not a queue");
        };
        assert_eq!(queue.max_track_ms, LEGACY_ROOM_MAX_TRACK_MS);
        assert_eq!(
            QueueState::default().max_track_ms,
            DEFAULT_ROOM_MAX_TRACK_MS
        );
    }

    #[test]
    fn room_limits_and_lengths() {
        let mut t = TrackRef {
            id: TrackId("youtube:abc".into()),
            url: "https://youtu.be/abc".into(),
            title: "a mix".into(),
            duration_ms: Some(2 * 60 * 60 * 1000),
        };
        assert!(t.fits(DEFAULT_ROOM_MAX_TRACK_MS));
        assert!(!t.fits(LEGACY_ROOM_MAX_TRACK_MS));
        t.duration_ms = None;
        assert!(!t.fits(MAX_TRACK_MS));
        assert_eq!(format_length(DEFAULT_ROOM_MAX_TRACK_MS), "3 h");
        assert_eq!(format_length(90 * 60 * 1000 + 59_999), "1 h 30 min");
        assert_eq!(format_length(45 * 60 * 1000), "45 min");
        assert_eq!(format_length(30_500), "30 s");
    }

    #[test]
    fn display_text_loses_escapes_and_invisible_characters() {
        let text = "hi\u{1b}[2J\n \u{202E}evil\u{200B} 🦀 Ñandú";
        assert_eq!(sanitize_display(text, 100), "hi[2J evil 🦀 Ñandú");
        assert_eq!(sanitize_display("abcdef", 3), "abc");
    }
}
