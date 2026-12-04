//! The host-authoritative queue. Runs only on the room creator.
//!
//! Peers send requests; the leader orders them, decides when tracks start
//! (once every peer is ready, or after a timeout) and broadcasts the result.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::protocol::{
    Anchor, HostMs, MAX_TRACK_MS, MAX_UPCOMING, MIN_ROOM_MAX_TRACK_MS, Message, NowPlaying, PeerId,
    QueueItem, QueueState, TrackId, format_length, sanitize_display,
};

/// Delay between "everyone is ready" and the first sample, so the start
/// message reaches every peer before it is due.
pub const START_LEAD_MS: i64 = 1_500;
/// Same idea for resuming after a pause.
pub const RESUME_LEAD_MS: i64 = 500;
/// Start the track anyway if some peer is still downloading after this long.
pub const READY_TIMEOUT_MS: i64 = 15_000;
pub const MAX_CHAT_LEN: usize = 1_000;
/// Chat rate limit per peer: bursts of up to this many messages...
pub const CHAT_BURST: i64 = 5;
/// ...then one message per this many ms. Chat beyond that is dropped.
pub const CHAT_INTERVAL_MS: i64 = 1_000;
/// Told to a peer whose chat was dropped (once per burst of dropped messages).
pub const CHAT_THROTTLED: &str = "slow down: chat is limited to about one message per second";
/// Queue requests (`add`, `skip`, `pause`, `resume`) per peer: bursts of up to this many...
pub const REQUEST_BURST: i64 = 5;
/// ...then one per this many ms. Each accepted one broadcasts the whole queue (up to ~36 KB),
/// so a flood would swamp every peer's link. Requests beyond that are dropped.
pub const REQUEST_INTERVAL_MS: i64 = 1_000;
/// Told to a peer whose requests were dropped (once per flood).
pub const REQUESTS_THROTTLED: &str =
    "slow down: add/skip/pause/resume are limited to about one per second";
/// Told to a peer the host removed, just before it is disconnected.
pub const KICKED: &str = "the host removed you from the room";

/// Told to a peer whose `add` is longer than the room allows.
pub fn too_long(title: &str, max_ms: i64) -> String {
    format!(
        "{title:?} is too long for this room: tracks can be at most {} (the host can change it with /maxlength)",
        format_length(max_ms)
    )
}

#[derive(Debug, Clone, PartialEq)]
pub enum LeaderEffect {
    Send {
        to: PeerId,
        msg: Message,
    },
    Broadcast(Message),
    /// Close `peer`'s connection (after sending what is already queued for it). The leader
    /// already treats it as gone: don't report it back with `peer_left`.
    Disconnect {
        peer: PeerId,
    },
}

/// A token bucket for one peer and one kind of message, in "ms of credit": each message
/// costs `interval` ms, credit refills 1 per ms up to `burst` messages.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bucket {
    credit: i64,
    at: HostMs,
    burst: i64,
    interval: i64,
    /// Already told the peer to slow down; forgotten once the bucket is full again (the
    /// peer paused), so a steady flood is warned once, not once per accepted message.
    warned: bool,
}

impl Bucket {
    pub(crate) fn new(burst: i64, interval: i64, now: HostMs) -> Self {
        Self {
            credit: burst * interval,
            at: now,
            burst,
            interval,
            warned: false,
        }
    }

    /// Adds the credit earned since the last call.
    fn refill(&mut self, now: HostMs) {
        let full = self.burst * self.interval;
        let elapsed = now.saturating_sub(self.at).max(0);
        self.credit = self.credit.saturating_add(elapsed).min(full);
        self.at = now;
        if self.credit == full {
            self.warned = false;
        }
    }

    /// Whether there is credit for `messages` messages now.
    pub(crate) fn has(&mut self, messages: i64, now: HostMs) -> bool {
        self.refill(now);
        self.credit >= messages * self.interval
    }

    /// Takes one message's credit if there is enough.
    pub(crate) fn take(&mut self, now: HostMs) -> bool {
        self.refill(now);
        if self.credit >= self.interval {
            self.credit -= self.interval;
            true
        } else {
            false
        }
    }

    /// `None` if the message may go through; otherwise what to send back: one notice per
    /// flood, then nothing.
    fn check(
        buckets: &mut HashMap<PeerId, Bucket>,
        from: &PeerId,
        (burst, interval, notice): (i64, i64, &str),
        now: HostMs,
    ) -> Option<Vec<LeaderEffect>> {
        let bucket = buckets
            .entry(from.clone())
            .or_insert_with(|| Bucket::new(burst, interval, now));
        if bucket.take(now) {
            return None;
        }
        if std::mem::replace(&mut bucket.warned, true) {
            return Some(vec![]);
        }
        Some(vec![LeaderEffect::Send {
            to: from.clone(),
            msg: Message::Notice {
                text: notice.into(),
            },
        }])
    }
}

const CHAT_LIMIT: (i64, i64, &str) = (CHAT_BURST, CHAT_INTERVAL_MS, CHAT_THROTTLED);
const REQUEST_LIMIT: (i64, i64, &str) = (REQUEST_BURST, REQUEST_INTERVAL_MS, REQUESTS_THROTTLED);

#[derive(Debug)]
pub struct Leader {
    /// The room creator, also listed in `peers`.
    host: PeerId,
    peers: BTreeSet<PeerId>,
    state: QueueState,
    /// Who has which queued track. Only holds ids that are in the queue, and peers that
    /// are in the room.
    ready: HashMap<TrackId, HashSet<PeerId>>,
    /// Host time at which the current track became current.
    current_since: HostMs,
    /// Chat rate limit per peer in the room.
    chat: HashMap<PeerId, Bucket>,
    /// Rate limit on queue requests (add, skip, pause, resume) per peer in the room.
    requests: HashMap<PeerId, Bucket>,
}

impl Leader {
    /// `host` is the leader's own peer, which also plays music.
    pub fn new(host: PeerId) -> Self {
        Self {
            peers: BTreeSet::from([host.clone()]),
            host,
            state: QueueState::default(),
            ready: HashMap::new(),
            current_since: 0,
            chat: HashMap::new(),
            requests: HashMap::new(),
        }
    }

    pub fn state(&self) -> &QueueState {
        &self.state
    }

    pub fn peers(&self) -> impl Iterator<Item = &PeerId> {
        self.peers.iter()
    }

    /// The network layer keeps the room at [`MAX_PEERS`](crate::protocol::MAX_PEERS).
    pub fn peer_joined(&mut self, peer: PeerId, _now: HostMs) -> Vec<LeaderEffect> {
        self.peers.insert(peer.clone());
        vec![
            LeaderEffect::Send {
                to: peer.clone(),
                msg: Message::Queue(self.state.clone()),
            },
            // A newcomer has nothing yet, so the set itself did not change.
            LeaderEffect::Send {
                to: peer,
                msg: self.readiness(),
            },
            self.roster(),
        ]
    }

    pub fn peer_left(&mut self, peer: &PeerId, now: HostMs) -> Vec<LeaderEffect> {
        if !self.peers.contains(peer) {
            return vec![];
        }
        self.tracking_readiness(|l| l.remove_peer(peer, now))
    }

    /// `peer_left` without the readiness broadcast (callers track it).
    fn remove_peer(&mut self, peer: &PeerId, now: HostMs) -> Vec<LeaderEffect> {
        self.peers.remove(peer);
        self.chat.remove(peer);
        self.requests.remove(peer);
        // A peer rejoining under the same name has to download again.
        for set in self.ready.values_mut() {
            set.remove(peer);
        }
        // The departed peer may have been the last one we were waiting for.
        let changed = self.try_start(now, false);
        let mut out = vec![self.roster()];
        out.extend(self.publish_if(changed));
        out
    }

    fn roster(&self) -> LeaderEffect {
        LeaderEffect::Broadcast(Message::Roster {
            peers: self.peers.iter().cloned().collect(),
            host: self.host.clone(),
        })
    }

    /// Who in the room has the current track.
    fn readiness(&self) -> Message {
        let track = self.state.now_playing.as_ref().map(|np| &np.item.track.id);
        let set = track.and_then(|id| self.ready.get(id));
        Message::Readiness {
            track: track.cloned(),
            ready: self
                .peers
                .iter()
                .filter(|p| set.is_some_and(|s| s.contains(*p)))
                .cloned()
                .collect(),
        }
    }

    /// Runs `f`, then broadcasts the readiness of the current track if it changed.
    fn tracking_readiness(
        &mut self,
        f: impl FnOnce(&mut Self) -> Vec<LeaderEffect>,
    ) -> Vec<LeaderEffect> {
        let before = self.readiness();
        let mut out = f(self);
        let after = self.readiness();
        if after != before {
            out.push(LeaderEffect::Broadcast(after));
        }
        out
    }

    pub fn handle(&mut self, from: &PeerId, msg: Message, now: HostMs) -> Vec<LeaderEffect> {
        if !self.peers.contains(from) {
            return vec![];
        }
        self.tracking_readiness(|l| l.apply(from, msg, now))
    }

    fn apply(&mut self, from: &PeerId, msg: Message, now: HostMs) -> Vec<LeaderEffect> {
        if matches!(
            msg,
            Message::Add { .. } | Message::Skip | Message::Pause | Message::Resume
        ) && let Some(out) = Bucket::check(&mut self.requests, from, REQUEST_LIMIT, now)
        {
            return out;
        }
        let changed = match msg {
            Message::Chat { text, .. } => {
                if let Some(out) = Bucket::check(&mut self.chat, from, CHAT_LIMIT, now) {
                    return out;
                }
                // Never trust the sender's claimed `from`. Control chars could inject
                // terminal escape sequences on other peers; invisible ones spoof text.
                let text = sanitize_display(&text, MAX_CHAT_LEN);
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
                // A full or oversized queue would no longer fit in a frame.
                let Some(track) = track.validated() else {
                    return vec![];
                };
                if !track.fits(self.state.max_track_ms) {
                    return vec![LeaderEffect::Send {
                        to: from.clone(),
                        msg: Message::Notice {
                            text: too_long(&track.title, self.state.max_track_ms),
                        },
                    }];
                }
                if self.state.upcoming.len() >= MAX_UPCOMING {
                    return vec![];
                }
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
            Message::Kick { peer } => {
                if *from != self.host || peer == self.host || !self.peers.contains(&peer) {
                    return vec![];
                }
                let mut out = vec![
                    LeaderEffect::Send {
                        to: peer.clone(),
                        msg: Message::Notice {
                            text: KICKED.into(),
                        },
                    },
                    LeaderEffect::Disconnect { peer: peer.clone() },
                ];
                out.extend(self.remove_peer(&peer, now));
                return out;
            }
            Message::MaxLength { ms } => {
                if *from != self.host || !(MIN_ROOM_MAX_TRACK_MS..=MAX_TRACK_MS).contains(&ms) {
                    return vec![];
                }
                // Tracks already queued stay: they passed the limit of their time.
                std::mem::replace(&mut self.state.max_track_ms, ms) != ms
            }
            Message::Pause => self.pause(now),
            Message::Resume => self.resume(now),
            Message::Ready { track } => {
                // Unknown ids would grow `ready` forever.
                if !self.is_queued(&track) {
                    return vec![];
                }
                let newly_ready = self.ready.entry(track).or_default().insert(from.clone());
                newly_ready && self.try_start(now, false)
            }
            // Leader-to-peer or handshake messages: never valid from a peer here.
            Message::Pong { .. }
            | Message::Queue(_)
            | Message::Hello { .. }
            | Message::Welcome { .. }
            | Message::Roster { .. }
            | Message::Notice { .. }
            | Message::Readiness { .. } => false,
        };
        self.publish_if(changed)
    }

    /// Call regularly (e.g. every 50 ms): handles ready timeouts and track ends.
    pub fn tick(&mut self, now: HostMs) -> Vec<LeaderEffect> {
        self.tracking_readiness(|l| l.tick_inner(now))
    }

    fn tick_inner(&mut self, now: HostMs) -> Vec<LeaderEffect> {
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
        // Forget tracks that left the queue. Peers re-announce them if they come back.
        let queued: HashSet<TrackId> = self.queued_ids().cloned().collect();
        self.ready.retain(|id, _| queued.contains(id));
    }

    fn queued_ids(&self) -> impl Iterator<Item = &TrackId> {
        self.state
            .now_playing
            .iter()
            .map(|np| &np.item)
            .chain(&self.state.upcoming)
            .map(|item| &item.track.id)
    }

    fn is_queued(&self, track: &TrackId) -> bool {
        self.queued_ids().any(|id| id == track)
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
                id: TrackId(format!("youtube:{id}")),
                url: format!("https://www.youtube.com/watch?v={id}"),
                title: id.into(),
                duration_ms: Some(60_000),
            },
        }
    }

    fn ready(id: &str) -> Message {
        Message::Ready {
            track: TrackId(format!("youtube:{id}")),
        }
    }

    fn anchor(l: &Leader) -> Option<Anchor> {
        l.state().now_playing.as_ref().unwrap().anchor
    }

    fn roster(names: &[&str]) -> LeaderEffect {
        LeaderEffect::Broadcast(Message::Roster {
            peers: names.iter().map(|n| peer(n)).collect(),
            host: peer("host"),
        })
    }

    fn readiness(track: Option<&str>, names: &[&str]) -> Message {
        Message::Readiness {
            track: track.map(|t| TrackId(format!("youtube:{t}"))),
            ready: names.iter().map(|n| peer(n)).collect(),
        }
    }

    /// The readiness broadcasts among `fx`.
    fn readiness_sent(fx: &[LeaderEffect]) -> Vec<Message> {
        fx.iter()
            .filter_map(|e| match e {
                LeaderEffect::Broadcast(m @ Message::Readiness { .. }) => Some(m.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn roster_is_broadcast_on_join_and_leave_and_names_the_host() {
        let mut l = Leader::new(peer("host"));
        let fx = l.peer_joined(peer("ana"), 0);
        assert_eq!(fx[2], roster(&["ana", "host"]));
        assert_eq!(l.peer_left(&peer("ana"), 10), vec![roster(&["host"])]);
        assert!(l.peer_left(&peer("ana"), 20).is_empty(), "already gone");
    }

    #[test]
    fn joiners_get_the_current_readiness() {
        let mut l = Leader::new(peer("host"));
        l.handle(&peer("host"), add("t"), 0);
        l.handle(&peer("host"), ready("t"), 0);
        let fx = l.peer_joined(peer("ana"), 10);
        assert_eq!(
            fx[1],
            LeaderEffect::Send {
                to: peer("ana"),
                msg: readiness(Some("t"), &["host"]),
            }
        );
        assert!(readiness_sent(&fx).is_empty(), "nobody else needs it");
    }

    #[test]
    fn readiness_is_broadcast_when_the_current_track_set_changes() {
        let mut l = Leader::new(peer("host"));
        l.peer_joined(peer("ana"), 0);
        l.peer_joined(peer("bob"), 0);
        let fx = l.handle(&peer("host"), add("a"), 0);
        assert_eq!(readiness_sent(&fx), [readiness(Some("a"), &[])]);
        l.handle(&peer("host"), add("b"), 0);

        let fx = l.handle(&peer("bob"), ready("a"), 10);
        assert_eq!(readiness_sent(&fx), [readiness(Some("a"), &["bob"])]);
        assert!(readiness_sent(&l.handle(&peer("bob"), ready("a"), 20)).is_empty());
        // Ready for an upcoming track doesn't change the current track's set...
        assert!(readiness_sent(&l.handle(&peer("ana"), ready("b"), 30)).is_empty());
        // ...but it shows once that track is current.
        let fx = l.handle(&peer("host"), Message::Skip, 40);
        assert_eq!(readiness_sent(&fx), [readiness(Some("b"), &["ana"])]);
        // The queue goes out first, then the readiness.
        assert!(matches!(fx[0], LeaderEffect::Broadcast(Message::Queue(_))));

        let fx = l.peer_left(&peer("ana"), 50);
        assert_eq!(readiness_sent(&fx), [readiness(Some("b"), &[])]);
        let fx = l.handle(&peer("host"), Message::Skip, 60);
        assert_eq!(readiness_sent(&fx), [readiness(None, &[])]);
    }

    #[test]
    fn readiness_is_kept_once_the_track_plays() {
        let mut l = Leader::new(peer("host"));
        l.handle(&peer("host"), add("t"), 0);
        l.handle(&peer("host"), ready("t"), 0);
        assert!(anchor(&l).is_some());
        let fx = l.peer_joined(peer("late"), 100);
        assert_eq!(
            fx[1],
            LeaderEffect::Send {
                to: peer("late"),
                msg: readiness(Some("t"), &["host"]),
            }
        );
        let fx = l.handle(&peer("late"), ready("t"), 3_000);
        assert_eq!(
            readiness_sent(&fx),
            [readiness(Some("t"), &["host", "late"])]
        );
        assert!(
            !fx.iter()
                .any(|e| matches!(e, LeaderEffect::Broadcast(Message::Queue(_))))
        );
    }

    #[test]
    fn a_peer_rejoining_under_the_same_name_is_not_ready() {
        let mut l = Leader::new(peer("host"));
        l.peer_joined(peer("ana"), 0);
        l.peer_joined(peer("bob"), 0);
        l.handle(&peer("host"), add("t"), 0);
        l.handle(&peer("ana"), ready("t"), 0);
        l.peer_left(&peer("ana"), 10);
        l.peer_joined(peer("ana"), 20);
        l.handle(&peer("host"), ready("t"), 30);
        l.handle(&peer("bob"), ready("t"), 30);
        assert_eq!(anchor(&l), None, "still waiting for the new ana");
        l.handle(&peer("ana"), ready("t"), 40);
        assert!(anchor(&l).is_some());
    }

    fn chat(l: &mut Leader, from: &str, now: HostMs) -> Vec<LeaderEffect> {
        l.handle(
            &peer(from),
            Message::Chat {
                from: peer(from),
                text: "hi".into(),
            },
            now,
        )
    }

    fn relayed(fx: &[LeaderEffect]) -> bool {
        matches!(fx, [LeaderEffect::Broadcast(Message::Chat { .. })])
    }

    fn notice(to: &str, text: &str) -> LeaderEffect {
        LeaderEffect::Send {
            to: peer(to),
            msg: Message::Notice { text: text.into() },
        }
    }

    #[test]
    fn chat_floods_are_cut_to_the_rate_limit() {
        let mut l = Leader::new(peer("host"));
        l.peer_joined(peer("ana"), 0);
        for i in 0..CHAT_BURST {
            assert!(relayed(&chat(&mut l, "ana", i)), "burst message {i}");
        }
        // Over the limit: told once, then dropped silently.
        assert_eq!(chat(&mut l, "ana", 10), vec![notice("ana", CHAT_THROTTLED)]);
        for t in 11..500 {
            assert!(chat(&mut l, "ana", t).is_empty());
        }
        // Others are not affected.
        assert!(relayed(&chat(&mut l, "host", 500)));
        // Credit comes back with time, one message per interval.
        assert!(relayed(&chat(&mut l, "ana", CHAT_INTERVAL_MS + 10)));
        assert!(
            chat(&mut l, "ana", CHAT_INTERVAL_MS + 20).is_empty(),
            "still the same flood: not warned again"
        );
        // A full burst again after a long pause, never more, and a new flood is warned.
        let later = 100 * CHAT_INTERVAL_MS;
        let sent = (0..20)
            .filter(|i| relayed(&chat(&mut l, "ana", later + i)))
            .count();
        assert_eq!(sent as i64, CHAT_BURST);
        let later = 200 * CHAT_INTERVAL_MS;
        let fx: Vec<_> = (0..=CHAT_BURST)
            .map(|i| chat(&mut l, "ana", later + i))
            .collect();
        assert_eq!(fx.last().unwrap(), &vec![notice("ana", CHAT_THROTTLED)]);
    }

    #[test]
    fn chat_limit_survives_hostile_clocks() {
        let mut l = Leader::new(peer("host"));
        // Time going backwards or jumping to extremes never panics or grants extra credit.
        for now in [i64::MAX, 0, i64::MIN, -5, i64::MAX] {
            chat(&mut l, "host", now);
        }
        let sent = (0..20)
            .filter(|_| relayed(&chat(&mut l, "host", i64::MAX)))
            .count();
        assert!(sent as i64 <= CHAT_BURST);
    }

    #[test]
    fn only_the_host_can_kick_and_never_itself() {
        let mut l = Leader::new(peer("host"));
        l.peer_joined(peer("ana"), 0);
        l.peer_joined(peer("bob"), 0);
        let kick = |p: &str| Message::Kick { peer: peer(p) };
        assert!(l.handle(&peer("ana"), kick("bob"), 1).is_empty());
        assert!(l.handle(&peer("host"), kick("host"), 1).is_empty());
        assert!(l.handle(&peer("host"), kick("nobody"), 1).is_empty());

        l.handle(&peer("host"), add("t"), 2);
        l.handle(&peer("bob"), ready("t"), 3);
        let fx = l.handle(&peer("host"), kick("bob"), 4);
        assert_eq!(fx[0], notice("bob", KICKED));
        assert_eq!(fx[1], LeaderEffect::Disconnect { peer: peer("bob") });
        assert_eq!(fx[2], roster(&["ana", "host"]));
        assert_eq!(
            readiness_sent(&fx),
            [readiness(Some("t"), &[])],
            "exactly once"
        );
        assert!(l.peer_left(&peer("bob"), 5).is_empty(), "already gone");
        assert!(l.handle(&peer("bob"), add("x"), 6).is_empty());
    }

    #[test]
    fn peers_cannot_forge_readiness() {
        let mut l = Leader::new(peer("host"));
        l.peer_joined(peer("ana"), 0);
        l.handle(&peer("host"), add("t"), 0);
        let forged = readiness(Some("t"), &["ana", "host"]);
        assert!(l.handle(&peer("ana"), forged, 10).is_empty());
        assert_eq!(anchor(&l), None);
    }

    #[test]
    fn peers_cannot_send_leader_only_messages() {
        let mut l = Leader::new(peer("host"));
        let forged = Message::Roster {
            peers: vec![peer("mallory")],
            host: peer("mallory"),
        };
        assert!(l.handle(&peer("host"), forged, 0).is_empty());
        assert!(
            l.handle(&peer("host"), Message::Welcome { you: peer("x") }, 0)
                .is_empty()
        );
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
    fn chat_control_characters_are_stripped() {
        let mut l = Leader::new(peer("host"));
        let text = "hi\u{1b}[2J\n there".to_string();
        let fx = l.handle(
            &peer("host"),
            Message::Chat {
                from: peer("host"),
                text,
            },
            0,
        );
        assert_eq!(
            fx,
            vec![LeaderEffect::Broadcast(Message::Chat {
                from: peer("host"),
                text: "hi[2J there".into()
            })]
        );
    }

    #[test]
    fn invalid_tracks_and_a_full_queue_are_rejected() {
        let mut l = Leader::new(peer("host"));
        let mut long = add("t");
        if let Message::Add { track } = &mut long {
            track.url = "x".repeat(crate::protocol::MAX_URL + 1);
        }
        assert!(l.handle(&peer("host"), long, 0).is_empty());
        // One per second, under the request rate limit.
        for i in 0..=MAX_UPCOMING + 5 {
            l.handle(&peer("host"), add(&format!("t{i}")), i as i64 * 1_000);
        }
        assert_eq!(l.state().upcoming.len(), MAX_UPCOMING);
    }

    #[test]
    fn request_floods_are_dropped_with_one_notice() {
        let mut l = Leader::new(peer("host"));
        l.peer_joined(peer("ana"), 0);
        l.handle(&peer("host"), add("a"), 0);
        let notice = LeaderEffect::Send {
            to: peer("ana"),
            msg: Message::Notice {
                text: REQUESTS_THROTTLED.into(),
            },
        };
        let mut broadcasts = 0;
        let mut notices = 0;
        // 100 pause/resume per second for 5 s.
        for i in 0..500 {
            let msg = if i % 2 == 0 {
                Message::Pause
            } else {
                Message::Resume
            };
            for e in l.handle(&peer("ana"), msg, i * 10) {
                match e {
                    LeaderEffect::Broadcast(Message::Queue(_)) => broadcasts += 1,
                    e if e == notice => notices += 1,
                    _ => {}
                }
            }
        }
        // The burst, then about one per second.
        assert!(
            broadcasts <= REQUEST_BURST + 5,
            "{broadcasts} queue broadcasts"
        );
        assert_eq!(notices, 1);
        // Others aren't affected, and the peer is served again after a pause.
        assert!(!l.handle(&peer("host"), Message::Skip, 5_000).is_empty());
        let fx = l.handle(&peer("ana"), add("b"), 20_000);
        assert!(
            fx.iter()
                .any(|e| matches!(e, LeaderEffect::Broadcast(Message::Queue(_)))),
            "{fx:?}"
        );
    }

    #[test]
    fn ready_is_only_kept_for_queued_tracks() {
        let mut l = Leader::new(peer("host"));
        l.peer_joined(peer("ana"), 0);
        for i in 0..1_000 {
            assert!(
                l.handle(&peer("ana"), ready(&format!("junk{i}")), 0)
                    .is_empty()
            );
        }
        assert!(l.ready.is_empty());

        l.handle(&peer("host"), add("a"), 0);
        l.handle(&peer("host"), add("b"), 0);
        l.handle(&peer("ana"), ready("a"), 0);
        l.handle(&peer("ana"), ready("b"), 0);
        l.handle(&peer("host"), Message::Skip, 10);
        assert_eq!(
            l.ready.keys().collect::<Vec<_>>(),
            [&TrackId("youtube:b".into())]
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
