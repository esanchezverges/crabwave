//! The host-authoritative queue. Runs only on the room creator.
//!
//! Peers send requests; the leader orders them, decides when tracks start
//! (once every peer is ready, or after a timeout) and broadcasts the result.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::protocol::{
    Anchor, HostMs, Message, NowPlaying, PeerId, QueueItem, QueueState, TrackId,
};

/// Delay between "everyone is ready" and the first sample, so the start
/// message reaches every peer before it is due.
pub const START_LEAD_MS: i64 = 1_500;
/// Same idea for resuming after a pause.
pub const RESUME_LEAD_MS: i64 = 500;
/// Start the track anyway if some peer is still downloading after this long.
pub const READY_TIMEOUT_MS: i64 = 15_000;
pub const MAX_CHAT_LEN: usize = 1_000;

#[derive(Debug, Clone, PartialEq)]
pub enum LeaderEffect {
    Send { to: PeerId, msg: Message },
    Broadcast(Message),
}

#[derive(Debug)]
pub struct Leader {
    peers: BTreeSet<PeerId>,
    state: QueueState,
    ready: HashMap<TrackId, HashSet<PeerId>>,
    /// Host time at which the current track became current.
    current_since: HostMs,
}

impl Leader {
    /// `host` is the leader's own peer, which also plays music.
    pub fn new(host: PeerId) -> Self {
        Self {
            peers: BTreeSet::from([host]),
            state: QueueState::default(),
            ready: HashMap::new(),
            current_since: 0,
        }
    }

    pub fn state(&self) -> &QueueState {
        &self.state
    }

    pub fn peer_joined(&mut self, peer: PeerId, _now: HostMs) -> Vec<LeaderEffect> {
        self.peers.insert(peer.clone());
        vec![LeaderEffect::Send {
            to: peer,
            msg: Message::Queue(self.state.clone()),
        }]
    }

    pub fn peer_left(&mut self, peer: &PeerId, now: HostMs) -> Vec<LeaderEffect> {
        if !self.peers.remove(peer) {
            return vec![];
        }
        // The departed peer may have been the last one we were waiting for.
        let changed = self.try_start(now, false);
        self.publish_if(changed)
    }

    pub fn handle(&mut self, from: &PeerId, msg: Message, now: HostMs) -> Vec<LeaderEffect> {
        if !self.peers.contains(from) {
            return vec![];
        }
        let changed = match msg {
            Message::Chat { text, .. } => {
                // Never trust the sender's claimed `from`.
                let text = text.chars().take(MAX_CHAT_LEN).collect();
                return vec![LeaderEffect::Broadcast(Message::Chat {
                    from: from.clone(),
                    text,
                })];
            }
            Message::Ping { sent_at } => {
                return vec![LeaderEffect::Send {
                    to: from.clone(),
                    msg: Message::Pong {
                        sent_at,
                        host_time: now,
                    },
                }];
            }
            Message::Add { track } => {
                self.state.upcoming.push(QueueItem {
                    track,
                    added_by: from.clone(),
                });
                if self.state.now_playing.is_none() {
                    self.advance(now);
                }
                true
            }
            Message::Skip => {
                let playing = self.state.now_playing.is_some();
                if playing {
                    self.advance(now);
                }
                playing
            }
            Message::Pause => self.pause(now),
            Message::Resume => self.resume(now),
            Message::Ready { track } => {
                let newly_ready = self.ready.entry(track).or_default().insert(from.clone());
                newly_ready && self.try_start(now, false)
            }
            Message::Pong { .. } | Message::Queue(_) => false,
        };
        self.publish_if(changed)
    }

    /// Call regularly (e.g. every 50 ms): handles ready timeouts and track ends.
    pub fn tick(&mut self, now: HostMs) -> Vec<LeaderEffect> {
        let Some(np) = &self.state.now_playing else {
            return vec![];
        };
        let changed = match (np.anchor, np.item.track.duration_ms) {
            (None, _) if now - self.current_since >= READY_TIMEOUT_MS => self.try_start(now, true),
            (Some(a), Some(duration)) if !a.paused && a.position_at(now) >= duration => {
                self.advance(now);
                true
            }
            _ => false,
        };
        self.publish_if(changed)
    }

    fn advance(&mut self, now: HostMs) {
        self.state.now_playing = None;
        if !self.state.upcoming.is_empty() {
            let item = self.state.upcoming.remove(0);
            self.state.now_playing = Some(NowPlaying { item, anchor: None });
            self.current_since = now;
            // Peers may have prefetched it already.
            self.try_start(now, false);
        }
    }

    /// Schedules the current track if it is waiting and every peer is ready (or `force`).
    fn try_start(&mut self, now: HostMs, force: bool) -> bool {
        let Some(np) = &mut self.state.now_playing else {
            return false;
        };
        if np.anchor.is_some() {
            return false;
        }
        let ready = self.ready.get(&np.item.track.id);
        let all_ready = self
            .peers
            .iter()
            .all(|p| ready.is_some_and(|r| r.contains(p)));
        if !(force || all_ready) {
            return false;
        }
        np.anchor = Some(Anchor {
            at: now + START_LEAD_MS,
            position_ms: 0,
            paused: false,
        });
        true
    }

    fn pause(&mut self, now: HostMs) -> bool {
        match self.current_anchor() {
            Some(a) if !a.paused => {
                *a = Anchor {
                    at: now,
                    position_ms: a.position_at(now),
                    paused: true,
                };
                true
            }
            _ => false,
        }
    }

    fn resume(&mut self, now: HostMs) -> bool {
        match self.current_anchor() {
            Some(a) if a.paused => {
                *a = Anchor {
                    at: now + RESUME_LEAD_MS,
                    position_ms: a.position_ms,
                    paused: false,
                };
                true
            }
            _ => false,
        }
    }

    fn current_anchor(&mut self) -> Option<&mut Anchor> {
        self.state.now_playing.as_mut()?.anchor.as_mut()
    }

    fn publish_if(&mut self, changed: bool) -> Vec<LeaderEffect> {
        if !changed {
            return vec![];
        }
        self.state.version += 1;
        vec![LeaderEffect::Broadcast(Message::Queue(self.state.clone()))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TrackRef;

    fn peer(name: &str) -> PeerId {
        PeerId(name.into())
    }

    fn add(id: &str) -> Message {
        Message::Add {
            track: TrackRef {
                id: TrackId(id.into()),
                url: format!("https://example.com/{id}"),
                title: id.into(),
                duration_ms: Some(60_000),
            },
        }
    }

    fn ready(id: &str) -> Message {
        Message::Ready {
            track: TrackId(id.into()),
        }
    }

    fn anchor(l: &Leader) -> Option<Anchor> {
        l.state().now_playing.as_ref().unwrap().anchor
    }

    #[test]
    fn chat_sender_cannot_be_spoofed() {
        let mut l = Leader::new(peer("host"));
        let fx = l.handle(
            &peer("host"),
            Message::Chat {
                from: peer("mallory"),
                text: "hi".into(),
            },
            0,
        );
        assert_eq!(
            fx,
            vec![LeaderEffect::Broadcast(Message::Chat {
                from: peer("host"),
                text: "hi".into()
            })]
        );
    }

    #[test]
    fn messages_from_unknown_peers_are_ignored() {
        let mut l = Leader::new(peer("host"));
        assert!(l.handle(&peer("stranger"), add("t"), 0).is_empty());
        assert!(l.state().now_playing.is_none());
    }

    #[test]
    fn track_starts_only_when_every_peer_is_ready() {
        let mut l = Leader::new(peer("host"));
        l.peer_joined(peer("ana"), 0);
        l.handle(&peer("host"), add("t"), 0);
        l.handle(&peer("host"), ready("t"), 50);
        assert_eq!(anchor(&l), None);
        l.handle(&peer("ana"), ready("t"), 100);
        assert_eq!(
            anchor(&l),
            Some(Anchor {
                at: 100 + START_LEAD_MS,
                position_ms: 0,
                paused: false
            })
        );
    }

    #[test]
    fn ready_timeout_starts_without_slow_peers() {
        let mut l = Leader::new(peer("host"));
        l.peer_joined(peer("slow"), 0);
        l.handle(&peer("host"), add("t"), 0);
        l.handle(&peer("host"), ready("t"), 10);
        assert!(l.tick(READY_TIMEOUT_MS - 1).is_empty());
        assert_eq!(l.tick(READY_TIMEOUT_MS).len(), 1);
        assert!(anchor(&l).is_some());
    }

    #[test]
    fn pause_freezes_position_and_resume_reschedules() {
        let mut l = Leader::new(peer("host"));
        l.handle(&peer("host"), add("t"), 0);
        l.handle(&peer("host"), ready("t"), 0);
        let start = START_LEAD_MS;
        l.handle(&peer("host"), Message::Pause, start + 4_000);
        assert_eq!(
            anchor(&l),
            Some(Anchor {
                at: start + 4_000,
                position_ms: 4_000,
                paused: true
            })
        );
        l.handle(&peer("host"), Message::Resume, start + 9_000);
        assert_eq!(
            anchor(&l),
            Some(Anchor {
                at: start + 9_000 + RESUME_LEAD_MS,
                position_ms: 4_000,
                paused: false
            })
        );
    }
}
