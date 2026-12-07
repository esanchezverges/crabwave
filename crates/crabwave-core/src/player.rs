//! Commands a [`crate::peer::Peer`] sends to its local audio player (mpv in production).

use crate::protocol::TrackId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayerCmd {
    /// Open the cached file for `track`, seek to `position_ms`, start paused or playing.
    Load {
        track: TrackId,
        position_ms: i64,
        paused: bool,
    },
    Seek(i64),
    SetPaused(bool),
    /// Playback speed in per mille of normal (1000), kept across tracks. Used for small
    /// nudges (±0.5 %) that correct drift without the audible gap of a seek.
    SetSpeed(i64),
    Stop,
}
