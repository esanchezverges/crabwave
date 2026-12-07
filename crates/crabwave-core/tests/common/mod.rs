//! Deterministic in-memory room: a fake network (per-peer latency), fake clocks
//! (per-peer offset), fake downloads (per-peer duration, scripted failures) and fake
//! players (per-peer playback rate and output latency), all driven by one simulated
//! "true" time.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};

use crabwave_core::leader::{Leader, LeaderEffect};
use crabwave_core::peer::{Peer, PeerEffect};
use crabwave_core::player::PlayerCmd;
use crabwave_core::protocol::{Message, PeerId, QueueState, TrackId, TrackRef};

pub const STEP_MS: i64 = 10;
/// Like crabwave-net: a peer with this many messages waiting to be sent is dropped as too
/// slow.
pub const SLOW_PEER_OUTBOX: usize = 1024;

#[derive(Debug, Clone, Copy)]
pub struct PeerSpec {
    /// Local clock = true time + this.
    pub clock_offset: i64,
    /// One-way latency to/from the leader.
    pub latency_ms: i64,
    pub download_ms: i64,
    /// 1.0 = perfect; 1.02 = the player runs 2% fast.
    pub playback_rate: f64,
    /// The audio device's latency: sound reaches the ear this long after the player
    /// decodes it (see [`Sim::heard`]). Not known to the peer unless the test tells it.
    pub output_latency_ms: i64,
    /// The leader's link to this peer, in bytes per ms (1 = 1 kB/s); `None` = unlimited.
    /// Messages are sent one after another, so a slow link builds up an outbox.
    pub bandwidth: Option<i64>,
    /// While paused, the player reports this much less than where it is, like mpv on a
    /// real output (it subtracts its audio buffer: ~110 ms on PulseAudio).
    pub paused_report_lag_ms: i64,
    /// While playing, the player reports this much less than where it is, like mpv on a
    /// real output: it reports what is being heard, so a seek lands here again.
    pub playing_report_lag_ms: i64,
    /// While playing, reports also swing between 0 and this much low (a sawtooth with a
    /// 200 ms period), like mpv's position stepping as its audio buffer refills.
    pub report_jitter_ms: i64,
}

impl Default for PeerSpec {
    fn default() -> Self {
        Self {
            clock_offset: 0,
            latency_ms: 0,
            download_ms: 1_000,
            playback_rate: 1.0,
            output_latency_ms: 0,
            bandwidth: None,
            paused_report_lag_ms: 0,
            playing_report_lag_ms: 0,
            report_jitter_ms: 0,
        }
    }
}

/// How a fake player's reports differ from where it really is.
#[derive(Debug, Clone, Copy)]
struct ReportLag {
    paused: i64,
    playing: i64,
    jitter: i64,
}

impl From<&PeerSpec> for ReportLag {
    fn from(spec: &PeerSpec) -> Self {
        Self {
            paused: spec.paused_report_lag_ms,
            playing: spec.playing_report_lag_ms,
            jitter: spec.report_jitter_ms,
        }
    }
}

const JITTER_PERIOD_MS: i64 = 200;

pub fn track(id: &str, duration_ms: i64) -> TrackRef {
    TrackRef {
        id: TrackId(format!("youtube:{id}")),
        url: format!("https://www.youtube.com/watch?v={id}"),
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
    /// Speed set by the peer, 1.0 = normal.
    speed: f64,
    report_lag: ReportLag,
}

impl FakePlayer {
    fn new(rate: f64, report_lag: ReportLag) -> Self {
        Self {
            loaded: None,
            base_pos: 0.0,
            base_t: 0,
            paused: false,
            rate,
            speed: 1.0,
            report_lag,
        }
    }

    /// What the player tells the peer (see [`PeerSpec::paused_report_lag_ms`] and the
    /// fields after it).
    fn reported(&self, t: i64) -> Option<i64> {
        let r = self.report_lag;
        let lag = if self.paused {
            r.paused
        } else {
            r.playing + r.jitter * (t % JITTER_PERIOD_MS) / JITTER_PERIOD_MS
        };
        Some(self.position(t)? - lag)
    }

    fn position_f(&self, t: i64) -> Option<f64> {
        self.loaded.as_ref()?;
        Some(if self.paused {
            self.base_pos
        } else {
            self.base_pos + (t - self.base_t) as f64 * self.rate * self.speed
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
            PlayerCmd::SetSpeed(permille) => self.speed = permille as f64 / 1000.0,
            PlayerCmd::Stop => self.loaded = None,
        }
    }
}

struct SimPeer {
    spec: PeerSpec,
    peer: Peer,
    player: FakePlayer,
    /// Downloads of a track that still have to fail before one succeeds.
    fail_plan: HashMap<TrackId, u32>,
    /// Downloads started, per track.
    attempts: HashMap<TrackId, u32>,
    /// Downloads cancelled, in order.
    cancelled: Vec<TrackId>,
    /// Seeks the peer asked its player for.
    seeks: usize,
    /// Speed changes the peer asked its player for.
    speed_changes: usize,
    /// Downloads in flight now, and the most ever at once.
    active: usize,
    max_active: usize,
    /// Last `Roster` received: (peers, host).
    roster: Option<(Vec<PeerId>, PeerId)>,
    /// Last `Readiness` received: (track, ready peers).
    readiness: Option<(Option<TrackId>, Vec<PeerId>)>,
    /// When the leader's link to this peer is free to send the next message.
    link_free_at: i64,
    /// Most messages ever waiting to be sent to this peer.
    max_outbox: usize,
}

impl SimPeer {
    fn new(spec: PeerSpec, now: i64) -> Self {
        Self {
            spec,
            peer: Peer::new(now),
            player: FakePlayer::new(spec.playback_rate, ReportLag::from(&spec)),
            seeks: 0,
            speed_changes: 0,
            fail_plan: HashMap::new(),
            attempts: HashMap::new(),
            cancelled: Vec::new(),
            active: 0,
            max_active: 0,
            roster: None,
            readiness: None,
            link_free_at: 0,
            max_outbox: 0,
        }
    }
}

struct FakeDownload {
    done_at: i64,
    peer: PeerId,
    track: TrackId,
    ok: bool,
}

enum Dest {
    Leader { from: PeerId },
    Peer(PeerId),
}

struct InFlight {
    at: i64,
    /// When it has left the sender (≤ `at`): before that it is in the sender's outbox.
    sent: i64,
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
    downloads: Vec<FakeDownload>,
    /// (receiver, sender, text)
    pub chat: Vec<(PeerId, PeerId, String)>,
    /// (peer, text)
    pub warnings: Vec<(PeerId, &'static str)>,
    /// (peer, tracks dropped): `QueueFull` effects.
    pub queue_full: Vec<(PeerId, usize)>,
    /// Connections being closed: (true time the last queued message arrives, peer).
    closing: Vec<(i64, PeerId)>,
    /// `Notice`s received: (receiver, text), oldest first. Kept after a peer leaves.
    notices: Vec<(PeerId, String)>,
    /// Peers the leader disconnected (kicked), in order.
    pub disconnected: Vec<PeerId>,
    /// Peers dropped because their outbox overflowed ([`SLOW_PEER_OUTBOX`]).
    pub too_slow: Vec<PeerId>,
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
        peers.insert(host.clone(), SimPeer::new(spec, spec.clock_offset));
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
            warnings: Vec::new(),
            queue_full: Vec::new(),
            too_slow: Vec::new(),
        }
    }

    fn leader_now(&self) -> i64 {
        self.t + self.peers[&self.host].spec.clock_offset
    }

    pub fn join(&mut self, name: &str, spec: PeerSpec) {
        let peer = id(name);
        let sim_peer = SimPeer::new(spec, self.t + spec.clock_offset);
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
            sent: self.t,
            dest: Dest::Leader { from },
            msg,
        });
    }

    /// `name`'s UI asks for `msg` through its `Peer` (`Peer::request`), which keeps count
    /// of the leader's rate limit.
    pub fn request(&mut self, name: &str, msg: Message) {
        let peer = id(name);
        let p = self.peers.get_mut(&peer).unwrap();
        let fx = p.peer.request(msg, self.t + p.spec.clock_offset);
        self.route_peer(&peer, fx);
    }

    /// `name` queues several tracks at once (a playlist): `Peer::add_many`.
    pub fn add_many(&mut self, name: &str, tracks: Vec<TrackRef>) {
        let peer = id(name);
        let p = self.peers.get_mut(&peer).unwrap();
        let fx = p.peer.add_many(tracks, self.t + p.spec.clock_offset);
        self.route_peer(&peer, fx);
    }

    /// `name` sets its output latency compensation (e.g. `/offset`).
    pub fn set_output_latency(&mut self, name: &str, ms: i64) {
        self.peers
            .get_mut(&id(name))
            .unwrap()
            .peer
            .set_output_latency(ms);
    }

    /// The next `times` downloads of `track` by `name` fail.
    pub fn fail_downloads(&mut self, name: &str, track: &str, times: u32) {
        let p = self.peers.get_mut(&id(name)).unwrap();
        p.fail_plan
            .insert(TrackId(format!("youtube:{track}")), times);
    }

    /// How many times `name` started downloading `track`.
    pub fn download_attempts(&self, name: &str, track: &str) -> u32 {
        let p = &self.peers[&id(name)];
        p.attempts
            .get(&TrackId(format!("youtube:{track}")))
            .copied()
            .unwrap_or(0)
    }

    /// Downloads `name` cancelled, in order.
    pub fn cancelled_downloads(&self, name: &str) -> Vec<TrackId> {
        self.peers[&id(name)].cancelled.clone()
    }

    /// The most downloads `name` ever ran at once.
    pub fn max_parallel_downloads(&self, name: &str) -> usize {
        self.peers[&id(name)].max_active
    }

    pub fn peer(&self, name: &str) -> &Peer {
        &self.peers[&id(name)].peer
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
            .partition(|d| d.done_at <= t);
        self.downloads = pending;
        for d in done {
            let Some(p) = self.peers.get_mut(&d.peer) else {
                continue;
            };
            p.active -= 1;
            let now = t + p.spec.clock_offset;
            let fx = if d.ok {
                p.peer.download_finished(d.track, now)
            } else {
                p.peer.download_failed(d.track, now)
            };
            self.route_peer(&d.peer, fx);
        }

        let fx = self.leader.tick(self.leader_now());
        self.route_leader(fx);

        let ids: Vec<PeerId> = self.peers.keys().cloned().collect();
        for peer in ids {
            let p = self.peers.get_mut(&peer).unwrap();
            let observed = p.player.reported(t);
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
                    self.deliver(to, msg);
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
                    let to: Vec<PeerId> = self
                        .peers
                        .keys()
                        .filter(|p| !self.closing.iter().any(|(_, c)| c == *p))
                        .cloned()
                        .collect();
                    for peer in to {
                        self.deliver(peer, msg.clone());
                    }
                }
            }
        }
    }

    /// Queues `msg` from the leader to `to`, through its link's bandwidth and latency. A
    /// peer whose outbox overflows is dropped, as crabwave-net does.
    fn deliver(&mut self, to: PeerId, msg: Message) {
        let t = self.t;
        let Some(p) = self.peers.get_mut(&to) else {
            return;
        };
        let sent = match p.spec.bandwidth {
            None => t,
            Some(bytes_per_ms) => {
                let size = serde_json::to_vec(&msg).unwrap().len() as i64;
                let start = p.link_free_at.max(t);
                p.link_free_at = start + (size + bytes_per_ms - 1) / bytes_per_ms;
                p.link_free_at
            }
        };
        let waiting = 1 + self
            .in_flight
            .iter()
            .filter(|m| m.sent > t && matches!(&m.dest, Dest::Peer(d) if *d == to))
            .count();
        p.max_outbox = p.max_outbox.max(waiting);
        let at = sent + p.spec.latency_ms;
        if waiting > SLOW_PEER_OUTBOX {
            self.too_slow.push(to.clone());
            self.leave(&to.0);
            return;
        }
        self.in_flight.push(InFlight {
            at,
            sent,
            dest: Dest::Peer(to),
            msg,
        });
    }

    /// Most messages ever waiting in the leader's outbox to `name`.
    pub fn max_outbox(&self, name: &str) -> usize {
        self.peers[&id(name)].max_outbox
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
                        sent: t,
                        dest: Dest::Leader { from: peer.clone() },
                        msg,
                    });
                }
                PeerEffect::Download(track) => {
                    *p.attempts.entry(track.id.clone()).or_default() += 1;
                    let ok = match p.fail_plan.get_mut(&track.id) {
                        Some(n) if *n > 0 => {
                            *n -= 1;
                            false
                        }
                        _ => true,
                    };
                    p.active += 1;
                    p.max_active = p.max_active.max(p.active);
                    self.downloads.push(FakeDownload {
                        done_at: t + p.spec.download_ms,
                        peer: peer.clone(),
                        track: track.id,
                        ok,
                    });
                }
                PeerEffect::CancelDownload(track) => {
                    let before = self.downloads.len();
                    self.downloads
                        .retain(|d| !(d.peer == *peer && d.track == track));
                    p.active -= before - self.downloads.len();
                    p.cancelled.push(track);
                }
                PeerEffect::Player(cmd) => {
                    match cmd {
                        PlayerCmd::Seek(_) => p.seeks += 1,
                        PlayerCmd::SetSpeed(_) => p.speed_changes += 1,
                        _ => {}
                    }
                    p.player.apply(cmd, t)
                }
                PeerEffect::Chat { from, text } => self.chat.push((peer.clone(), from, text)),
                PeerEffect::Warning(text) => self.warnings.push((peer.clone(), text)),
                PeerEffect::QueueFull { dropped } => self.queue_full.push((peer.clone(), dropped)),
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

    /// Seeks `name` has asked its player for so far.
    pub fn seeks(&self, name: &str) -> usize {
        self.peers[&id(name)].seeks
    }

    /// Speed changes `name` has asked its player for so far.
    pub fn speed_changes(&self, name: &str) -> usize {
        self.peers[&id(name)].speed_changes
    }

    /// The position `name` shows on screen (`Peer::room_position`).
    pub fn room_position(&self, name: &str) -> Option<i64> {
        let p = &self.peers[&id(name)];
        p.peer.room_position(self.t + p.spec.clock_offset)
    }

    pub fn position(&self, name: &str) -> Option<i64> {
        self.peers[&id(name)].player.position(self.t)
    }

    /// What `name` hears: the player's position minus the device's output latency.
    pub fn heard(&self, name: &str) -> Option<i64> {
        let p = &self.peers[&id(name)];
        Some(p.player.position(self.t)? - p.spec.output_latency_ms)
    }

    /// Max minus min player position, if every peer has the current track loaded.
    pub fn spread(&self) -> Option<i64> {
        self.spread_by(|p, t| p.player.position(t))
    }

    /// Like [`Sim::spread`], but of what each peer hears (see [`Sim::heard`]).
    pub fn heard_spread(&self) -> Option<i64> {
        self.spread_by(|p, t| Some(p.player.position(t)? - p.spec.output_latency_ms))
    }

    fn spread_by(&self, at: impl Fn(&SimPeer, i64) -> Option<i64>) -> Option<i64> {
        let current = self.now_playing()?;
        let mut positions = Vec::new();
        for p in self.peers.values() {
            if p.player.loaded.as_ref() != Some(&current) {
                return None;
            }
            positions.push(at(p, self.t)?);
        }
        Some(positions.iter().max()? - positions.iter().min()?)
    }
}
