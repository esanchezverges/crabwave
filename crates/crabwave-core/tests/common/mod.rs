//! Deterministic in-memory room: a fake network (per-peer latency), fake clocks
//! (per-peer offset), fake downloads (per-peer duration) and fake players
//! (per-peer playback rate), all driven by one simulated "true" time.

#![allow(dead_code)]

use std::collections::BTreeMap;

use crabwave_core::leader::{Leader, LeaderEffect};
use crabwave_core::peer::{Peer, PeerEffect};
use crabwave_core::player::PlayerCmd;
use crabwave_core::protocol::{Message, PeerId, QueueState, TrackId, TrackRef};

pub const STEP_MS: i64 = 10;

#[derive(Debug, Clone, Copy)]
pub struct PeerSpec {
    /// Local clock = true time + this.
    pub clock_offset: i64,
    /// One-way latency to/from the leader.
    pub latency_ms: i64,
    pub download_ms: i64,
    /// 1.0 = perfect; 1.02 = the player runs 2% fast.
    pub playback_rate: f64,
}

impl Default for PeerSpec {
    fn default() -> Self {
        Self {
            clock_offset: 0,
            latency_ms: 0,
            download_ms: 1_000,
            playback_rate: 1.0,
        }
    }
}

pub fn track(id: &str, duration_ms: i64) -> TrackRef {
    TrackRef {
        id: TrackId(id.into()),
        url: format!("https://example.com/{id}"),
        title: id.into(),
        duration_ms: Some(duration_ms),
    }
}

#[derive(Debug)]
struct FakePlayer {
    loaded: Option<TrackId>,
    base_pos: f64,
    base_t: i64,
    paused: bool,
    rate: f64,
}

impl FakePlayer {
    fn new(rate: f64) -> Self {
        Self {
            loaded: None,
            base_pos: 0.0,
            base_t: 0,
            paused: false,
            rate,
        }
    }

    fn position_f(&self, t: i64) -> Option<f64> {
        self.loaded.as_ref()?;
        Some(if self.paused {
            self.base_pos
        } else {
            self.base_pos + (t - self.base_t) as f64 * self.rate
        })
    }

    fn position(&self, t: i64) -> Option<i64> {
        self.position_f(t).map(|p| p.round() as i64)
    }

    fn apply(&mut self, cmd: PlayerCmd, t: i64) {
        self.base_pos = self.position_f(t).unwrap_or(0.0);
        self.base_t = t;
        match cmd {
            PlayerCmd::Load {
                track,
                position_ms,
                paused,
            } => {
                self.loaded = Some(track);
                self.base_pos = position_ms as f64;
                self.paused = paused;
            }
            PlayerCmd::Seek(p) => self.base_pos = p as f64,
            PlayerCmd::SetPaused(p) => self.paused = p,
            PlayerCmd::Stop => self.loaded = None,
        }
    }
}

struct SimPeer {
    spec: PeerSpec,
    peer: Peer,
    player: FakePlayer,
    /// Last `Roster` received: (peers, host).
    roster: Option<(Vec<PeerId>, PeerId)>,
    /// Last `Readiness` received: (track, ready peers).
    readiness: Option<(Option<TrackId>, Vec<PeerId>)>,
}

enum Dest {
    Leader { from: PeerId },
    Peer(PeerId),
}

struct InFlight {
    at: i64,
    dest: Dest,
    msg: Message,
}

pub struct Sim {
    /// True (simulated) time.
    pub t: i64,
    host: PeerId,
    leader: Leader,
    peers: BTreeMap<PeerId, SimPeer>,
    in_flight: Vec<InFlight>,
    downloads: Vec<(i64, PeerId, TrackId)>,
    /// (receiver, sender, text)
    pub chat: Vec<(PeerId, PeerId, String)>,
    /// Connections being closed: (true time the last queued message arrives, peer).
    closing: Vec<(i64, PeerId)>,
    /// `Notice`s received: (receiver, text), oldest first. Kept after a peer leaves.
    notices: Vec<(PeerId, String)>,
    /// Peers the leader disconnected (kicked), in order.
    pub disconnected: Vec<PeerId>,
}

fn id(name: &str) -> PeerId {
    PeerId(name.into())
}

impl Sim {
    /// Creates a room hosted by `host`. The host also plays music; its link to the leader has 0 latency.
    pub fn new(host: &str, spec: PeerSpec) -> Self {
        let spec = PeerSpec {
            latency_ms: 0,
            ..spec
        };
        let host = id(host);
        let mut peers = BTreeMap::new();
        peers.insert(
            host.clone(),
            SimPeer {
                spec,
                peer: Peer::new(spec.clock_offset),
                player: FakePlayer::new(spec.playback_rate),
                roster: None,
                readiness: None,
            },
        );
        Self {
            t: 0,
            leader: Leader::new(host.clone()),
            host,
            peers,
            in_flight: Vec::new(),
            downloads: Vec::new(),
            chat: Vec::new(),
            closing: Vec::new(),
            notices: Vec::new(),
            disconnected: Vec::new(),
        }
    }

    fn leader_now(&self) -> i64 {
        self.t + self.peers[&self.host].spec.clock_offset
    }

    pub fn join(&mut self, name: &str, spec: PeerSpec) {
        let peer = id(name);
        let sim_peer = SimPeer {
            spec,
            peer: Peer::new(self.t + spec.clock_offset),
            player: FakePlayer::new(spec.playback_rate),
            roster: None,
            readiness: None,
        };
        self.peers.insert(peer.clone(), sim_peer);
        let fx = self.leader.peer_joined(peer, self.leader_now());
        self.route_leader(fx);
    }

    pub fn leave(&mut self, name: &str) {
        let peer = id(name);
        self.peers.remove(&peer);
        let fx = self.leader.peer_left(&peer, self.leader_now());
        self.route_leader(fx);
    }

    /// `name`'s UI sends `msg` to the leader.
    pub fn send(&mut self, name: &str, msg: Message) {
        let from = id(name);
        let at = self.t + self.peers[&from].spec.latency_ms;
        self.in_flight.push(InFlight {
            at,
            dest: Dest::Leader { from },
            msg,
        });
    }

    pub fn run_for(&mut self, ms: i64) {
        let end = self.t + ms;
        while self.t < end {
            self.step();
        }
    }

    /// Runs and returns the worst spread between peers seen while all were playing the same track.
    pub fn run_tracking_spread(&mut self, ms: i64) -> i64 {
        let end = self.t + ms;
        let mut worst = 0;
        while self.t < end {
            self.step();
            if let Some(s) = self.spread() {
                worst = worst.max(s);
            }
        }
        worst
    }

    pub fn step(&mut self) {
        self.t += STEP_MS;
        let t = self.t;

        let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.in_flight)
            .into_iter()
            .partition(|m| m.at <= t);
        self.in_flight = rest;
        for m in due {
            match m.dest {
                Dest::Leader { from } => {
                    let fx = self.leader.handle(&from, m.msg, self.leader_now());
                    self.route_leader(fx);
                }
                Dest::Peer(to) => {
                    let Some(p) = self.peers.get_mut(&to) else {
                        continue;
                    };
                    match &m.msg {
                        Message::Roster { peers, host } => {
                            p.roster = Some((peers.clone(), host.clone()))
                        }
                        Message::Readiness { track, ready } => {
                            p.readiness = Some((track.clone(), ready.clone()))
                        }
                        Message::Notice { text } => self.notices.push((to.clone(), text.clone())),
                        _ => {}
                    }
                    let fx = p.peer.handle(m.msg, t + p.spec.clock_offset);
                    self.route_peer(&to, fx);
                }
            }
        }

        let (closed, still): (Vec<_>, Vec<_>) = std::mem::take(&mut self.closing)
            .into_iter()
            .partition(|(at, _)| *at <= t);
        self.closing = still;
        for (_, peer) in closed {
            self.peers.remove(&peer);
            self.in_flight
                .retain(|m| !matches!(&m.dest, Dest::Leader { from } if *from == peer));
        }

        let (done, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut self.downloads)
            .into_iter()
            .partition(|d| d.0 <= t);
        self.downloads = pending;
        for (_, peer, track) in done {
            let Some(p) = self.peers.get_mut(&peer) else {
                continue;
            };
            let fx = p.peer.download_finished(track);
            self.route_peer(&peer, fx);
        }

        let fx = self.leader.tick(self.leader_now());
        self.route_leader(fx);

        let ids: Vec<PeerId> = self.peers.keys().cloned().collect();
        for peer in ids {
            let p = self.peers.get_mut(&peer).unwrap();
            let observed = p.player.position(t);
            let fx = p.peer.tick(t + p.spec.clock_offset, observed);
            self.route_peer(&peer, fx);
        }
    }

    fn route_leader(&mut self, fx: Vec<LeaderEffect>) {
        for e in fx {
            match e {
                LeaderEffect::Send { to, msg } => {
                    if self.closing.iter().any(|(_, c)| *c == to) {
                        continue;
                    }
                    if let Some(p) = self.peers.get(&to) {
                        let at = self.t + p.spec.latency_ms;
                        self.in_flight.push(InFlight {
                            at,
                            dest: Dest::Peer(to),
                            msg,
                        });
                    }
                }
                // The network closes the connection once what is queued is sent: messages
                // already in flight still arrive, nothing after.
                LeaderEffect::Disconnect { peer } => {
                    let flushed = self
                        .in_flight
                        .iter()
                        .filter(|m| matches!(&m.dest, Dest::Peer(to) if *to == peer))
                        .map(|m| m.at)
                        .max()
                        .unwrap_or(self.t);
                    self.closing.push((flushed, peer.clone()));
                    self.disconnected.push(peer);
                }
                LeaderEffect::Broadcast(msg) => {
                    for (to, p) in &self.peers {
                        if self.closing.iter().any(|(_, c)| c == to) {
                            continue;
                        }
                        let at = self.t + p.spec.latency_ms;
                        self.in_flight.push(InFlight {
                            at,
                            dest: Dest::Peer(to.clone()),
                            msg: msg.clone(),
                        });
                    }
                }
            }
        }
    }

    fn route_peer(&mut self, peer: &PeerId, fx: Vec<PeerEffect>) {
        let t = self.t;
        let Some(p) = self.peers.get_mut(peer) else {
            return;
        };
        for e in fx {
            match e {
                PeerEffect::ToLeader(msg) => {
                    let at = t + p.spec.latency_ms;
                    self.in_flight.push(InFlight {
                        at,
                        dest: Dest::Leader { from: peer.clone() },
                        msg,
                    });
                }
                PeerEffect::Download(track) => {
                    self.downloads
                        .push((t + p.spec.download_ms, peer.clone(), track.id))
                }
                PeerEffect::Player(cmd) => p.player.apply(cmd, t),
                PeerEffect::Chat { from, text } => self.chat.push((peer.clone(), from, text)),
            }
        }
    }

    /// The leader's authoritative queue.
    pub fn queue(&self) -> &QueueState {
        self.leader.state()
    }

    pub fn now_playing(&self) -> Option<TrackId> {
        self.leader
            .state()
            .now_playing
            .as_ref()
            .map(|np| np.item.track.id.clone())
    }

    pub fn loaded(&self, name: &str) -> Option<TrackId> {
        self.peers[&id(name)].player.loaded.clone()
    }

    /// The last roster `name` received: (peers, host).
    pub fn roster_seen_by(&self, name: &str) -> Option<(Vec<PeerId>, PeerId)> {
        self.peers[&id(name)].roster.clone()
    }

    /// Whether `name` is still connected.
    pub fn connected(&self, name: &str) -> bool {
        self.peers.contains_key(&id(name))
    }

    /// The `Notice`s `name` received, oldest first.
    pub fn notices_seen_by(&self, name: &str) -> Vec<String> {
        self.notices
            .iter()
            .filter(|(to, _)| to.0 == name)
            .map(|(_, text)| text.clone())
            .collect()
    }

    /// The last readiness `name` received: (track, who has it).
    pub fn readiness_seen_by(&self, name: &str) -> Option<(Option<TrackId>, Vec<PeerId>)> {
        self.peers[&id(name)].readiness.clone()
    }

    pub fn position(&self, name: &str) -> Option<i64> {
        self.peers[&id(name)].player.position(self.t)
    }

    /// Max minus min player position, if every peer has the current track loaded.
    pub fn spread(&self) -> Option<i64> {
        let current = self.now_playing()?;
        let mut positions = Vec::new();
        for p in self.peers.values() {
            if p.player.loaded.as_ref() != Some(&current) {
                return None;
            }
            positions.push(p.player.position(self.t)?);
        }
        Some(positions.iter().max()? - positions.iter().min()?)
    }
}
