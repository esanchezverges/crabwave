//! Pure, I/O-free logic for crabwave.
//!
//! Everything here is a deterministic state machine: it takes inputs (messages,
//! the current time, what the player reports) and returns effects (messages to
//! send, downloads to start, player commands). It never touches the network,
//! the filesystem, a real clock or a real audio player. That makes the whole
//! sync logic testable in milliseconds with a simulated room (see `tests/`).
//!
//! - [`leader::Leader`] runs on the host and owns the queue order and timing.
//! - [`peer::Peer`] runs on every client (the host too) and drives its player.

pub mod leader;
pub mod link;
pub mod peer;
pub mod player;
pub mod protocol;
pub mod sync;
