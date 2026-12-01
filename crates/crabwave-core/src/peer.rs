//! Per-client logic: mirrors the leader's queue, downloads tracks, keeps the
//! clock synced and steers the local player to where playback should be.

use std::collections::HashSet;

use crate::player::PlayerCmd;
use crate::protocol::{LocalMs, Message, PeerId, QueueState, TrackId, TrackRef};
use crate::sync::{ClockSync, Expected};

/// While playing, re-seek when the player is further off than this.
pub const DRIFT_THRESHOLD_MS: i64 = 250;
/// While held (paused / waiting to start) seeking is inaudible, so be strict.
pub const HOLD_TOLERANCE_MS: i64 = 20;
/// Give the player time to settle after a load/seek before correcting again.
pub const SEEK_COOLDOWN_MS: i64 = 1_000;
pub const PING_INTERVAL_FAST_MS: i64 = 200;
pub const PING_INTERVAL_MS: i64 = 2_000;

#[derive(Debug, Clone, PartialEq)]
pub enum PeerEffect {
    ToLeader(Message),
    /// Fetch this track into the local cache, then call [`Peer::download_finished`].
    Download(TrackRef),
    Player(PlayerCmd),
    /// A chat line to show in the UI.
    Chat {
        from: PeerId,
        text: String,
    },
}

#[derive(Debug)]
pub struct Peer {
    clock: ClockSync,
    queue: QueueState,
    requested: HashSet<TrackId>,
    available: HashSet<TrackId>,
    /// Queued tracks we told the leader we have. The leader forgets a track once it leaves
    /// the queue, so we do too, and announce it again if it is queued again.
    announced: HashSet<TrackId>,
    /// What we last told the player (not what it reports).
    loaded: Option<TrackId>,
    paused: bool,
    last_seek_at: Option<LocalMs>,
    next_ping_at: LocalMs,
}

impl Peer {
    pub fn new(now: LocalMs) -> Self {
        Self {
            clock: ClockSync::new(),
            queue: QueueState::default(),
            requested: HashSet::new(),
            available: HashSet::new(),
            announced: HashSet::new(),
            loaded: None,
            paused: false,
            last_seek_at: None,
            next_ping_at: now,
        }
    }

    pub fn queue(&self) -> &QueueState {
        &self.queue
    }

    pub fn clock_offset(&self) -> Option<i64> {
        self.clock.offset()
    }

    pub fn handle(&mut self, msg: Message, now: LocalMs) -> Vec<PeerEffect> {
        match msg {
            Message::Queue(state) => {
                if state.version < self.queue.version {
                    return vec![];
                }
                self.queue = state;
                let queued: HashSet<TrackId> =
                    queued_tracks(&self.queue).map(|t| t.id.clone()).collect();
                self.announced.retain(|id| queued.contains(id));
                // Download the current track first, then prefetch the rest in order.
                let mut out = Vec::new();
                for track in queued_tracks(&self.queue) {
                    if self.requested.insert(track.id.clone()) {
                        out.push(PeerEffect::Download(track.clone()));
                    } else if self.available.contains(&track.id)
                        && self.announced.insert(track.id.clone())
                    {
                        out.push(PeerEffect::ToLeader(Message::Ready {
                            track: track.id.clone(),
                        }));
                    }
                }
                out
            }
            Message::Pong { sent_at, host_time } => {
                self.clock.record(sent_at, host_time, now);
                vec![]
            }
            Message::Chat { from, text } => vec![PeerEffect::Chat { from, text }],
            _ => vec![],
        }
    }

    pub fn download_finished(&mut self, track: TrackId) -> Vec<PeerEffect> {
        self.available.insert(track.clone());
        let queued = queued_tracks(&self.queue).any(|t| t.id == track);
        if queued && self.announced.insert(track.clone()) {
            vec![PeerEffect::ToLeader(Message::Ready { track })]
        } else {
            vec![] // announced when it is queued again
        }
    }

    /// Call regularly (e.g. every 50 ms) with the position the player reports.
    pub fn tick(&mut self, now: LocalMs, observed_position: Option<i64>) -> Vec<PeerEffect> {
        let mut out = Vec::new();
        if now >= self.next_ping_at {
            out.push(PeerEffect::ToLeader(Message::Ping { sent_at: now }));
            let interval = if self.clock.is_settled() {
                PING_INTERVAL_MS
            } else {
                PING_INTERVAL_FAST_MS
            };
            self.next_ping_at = now + interval;
        }
        let Some(host_now) = self.clock.to_host(now) else {
            return out;
        };

        let target = self
            .queue
            .now_playing
            .as_ref()
            .filter(|np| self.available.contains(&np.item.track.id))
            .map(|np| {
                // Waiting for the start: preload paused at 0 so starting is instant.
                let expected = np
                    .anchor
                    .map_or(Expected::Hold(0), |a| a.expected(host_now));
                (np.item.track.id.clone(), expected)
            });
        let Some((track, expected)) = target else {
            if self.loaded.take().is_some() {
                out.push(PeerEffect::Player(PlayerCmd::Stop));
            }
            return out;
        };
        let (position, hold) = (expected.position(), expected.is_hold());

        if self.loaded.as_ref() != Some(&track) {
            out.push(PeerEffect::Player(PlayerCmd::Load {
                track: track.clone(),
                position_ms: position,
                paused: hold,
            }));
            self.loaded = Some(track);
            self.paused = hold;
            self.last_seek_at = Some(now);
            return out;
        }
        if self.paused != hold {
            out.push(PeerEffect::Player(PlayerCmd::SetPaused(hold)));
            self.paused = hold;
        }
        if let Some(observed) = observed_position {
            let tolerance = if hold {
                HOLD_TOLERANCE_MS
            } else {
                DRIFT_THRESHOLD_MS
            };
            let cooled_down = self
                .last_seek_at
                .is_none_or(|t| now - t >= SEEK_COOLDOWN_MS);
            if (observed - position).abs() > tolerance && cooled_down {
                out.push(PeerEffect::Player(PlayerCmd::Seek(position)));
                self.last_seek_at = Some(now);
            }
        }
        out
    }
}

/// The current track, then the upcoming ones, in order.
fn queued_tracks(queue: &QueueState) -> impl Iterator<Item = &TrackRef> {
    queue
        .now_playing
        .iter()
        .map(|np| &np.item)
        .chain(&queue.upcoming)
        .map(|item| &item.track)
}
