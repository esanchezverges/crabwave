//! Per-client logic: mirrors the leader's queue, downloads tracks, keeps the
//! clock synced and steers the local player to where playback should be.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::leader::{Bucket, REQUEST_BURST, REQUEST_INTERVAL_MS};
use crate::player::PlayerCmd;
use crate::protocol::{
    LocalMs, MAX_TRACK_MS, MAX_UPCOMING, MIN_ROOM_MAX_TRACK_MS, Message, PeerId, QueueState,
    TrackId, TrackRef,
};
use crate::sync::{ClockSync, Expected};

/// While playing, seek only when the player is further off than this. Every seek flushes
/// the audio output (a short gap or skip you can hear), so smaller drift is corrected by
/// playing slightly faster or slower instead (see [`SPEED_START_MS`]). A late joiner loads
/// straight at the right position and doesn't need a seek.
pub const DRIFT_THRESHOLD_MS: i64 = 1_000;
/// The first check after a track loads or starts is stricter: one seek right after a
/// start (e.g. an audio device that took a second to wake up) is better than minutes of
/// nudging. Only once, so a player that keeps reporting behind can't loop.
pub const SETTLE_THRESHOLD_MS: i64 = 250;
/// While playing, start nudging the player's speed when it is further off than this...
pub const SPEED_START_MS: i64 = 80;
/// ...and go back to normal speed once it is within this.
pub const SPEED_STOP_MS: i64 = 20;
/// How much faster or slower the player goes while nudged, in per mille of normal speed:
/// 0.5 %, ~9 cents of pitch (mpv runs with `--audio-pitch-correction=no`, so it resamples
/// rather than time-stretching, which is what sounds clean). Catches up 5 ms per second:
/// far more than real players drift.
pub const SPEED_NUDGE_PERMILLE: i64 = 5;
/// Normal speed, in per mille.
pub const NORMAL_SPEED: i64 = 1_000;
/// While playing, drift is judged on the highest of this many reports (1 s at the client's
/// 50 ms tick), not on one report. On a real output mpv's position only moves when it
/// writes audio: between writes it stands still while the music goes on, then jumps ahead
/// (measured on PulseAudio: a sawtooth up to ~350 ms deep with a large buffer). Single
/// reports are mostly low; the highest one in a window is the one taken right after a
/// write, the closest to the truth.
pub const DRIFT_WINDOW: usize = 20;
/// While held (paused / waiting to start) seeking is inaudible, so be strict.
pub const HOLD_TOLERANCE_MS: i64 = 20;
/// Give the player time to settle after a load/seek before correcting again.
pub const SEEK_COOLDOWN_MS: i64 = 1_000;
/// When a held player starts, seek first (still paused, so inaudible) if it is further
/// off than this: the start reached us late, e.g. because of a large output latency.
/// Above the client's tick so on-time starts are left alone.
pub const LATE_START_MS: i64 = 100;
pub const PING_INTERVAL_FAST_MS: i64 = 200;
pub const PING_INTERVAL_MS: i64 = 2_000;
/// At most one [`PeerEffect::Warning`] about ignored queues per this long, so a hostile
/// host can't flood the user with them.
pub const INVALID_QUEUE_WARNING_INTERVAL_MS: i64 = 60_000;
/// Shown when a queue from the host is ignored.
pub const INVALID_QUEUE_WARNING: &str =
    "ignored an invalid queue from the host (a link or track this client refuses)";
/// Pings remembered while waiting for their pong; older ones are forgotten.
const PINGS_IN_FLIGHT: usize = 16;
/// Largest output latency compensation accepted, below [`crate::leader::START_LEAD_MS`] so a
/// track start still reaches this peer before it has to start playing.
pub const MAX_OUTPUT_LATENCY_MS: i64 = 1_000;
/// After a failed download, wait this long before each retry. One entry per retry: after
/// the last one fails, the peer gives up on that track.
pub const DOWNLOAD_RETRY_DELAYS_MS: [i64; 3] = [2_000, 5_000, 15_000];
/// Requests the leader's rate limit always has room for when [`Peer::add_many`] trickles a
/// playlist in, so the user's own `skip` or `pause` still goes through meanwhile.
pub const RESERVED_REQUESTS: i64 = 2;

/// How long to wait before trying a download again after `failures` failed attempts
/// (1 = the first attempt failed). `None`: give up.
pub fn retry_delay(failures: u32) -> Option<i64> {
    let i = usize::try_from(failures.checked_sub(1)?).ok()?;
    DOWNLOAD_RETRY_DELAYS_MS.get(i).copied()
}

/// This peer's copy of a queued track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStatus {
    /// Not started: another download runs first (one at a time, in queue order).
    Queued,
    Downloading,
    Ready,
    /// Failed `failures` times; tried again after a delay.
    Retrying {
        failures: u32,
    },
    /// Every attempt failed. Tried afresh only if the track leaves the queue and comes back.
    Failed,
}

#[derive(Debug, Clone, Copy)]
struct Failure {
    count: u32,
    /// `None` once the peer gave up.
    retry_at: Option<LocalMs>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PeerEffect {
    ToLeader(Message),
    /// Fetch this track into the local cache, then call [`Peer::download_finished`] or
    /// [`Peer::download_failed`]. Only one download is asked for at a time.
    Download(TrackRef),
    /// Stop the running download of this track (it left the queue). No report is expected:
    /// the next [`PeerEffect::Download`] may follow right away.
    CancelDownload(TrackId),
    Player(PlayerCmd),
    /// Something to tell the user (fixed text, rate-limited by `Peer`).
    Warning(&'static str),
    /// The queue filled up before every track from [`Peer::add_many`] was sent: these many
    /// were dropped.
    QueueFull {
        dropped: usize,
    },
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
    available: HashSet<TrackId>,
    /// The download in progress: the first queued track that is missing and not waiting
    /// for a retry. One at a time keeps the current track's download fast and still
    /// prefetches the next ones while it plays.
    downloading: Option<TrackId>,
    /// Queued tracks whose download failed.
    failures: HashMap<TrackId, Failure>,
    /// Queued tracks we told the leader we have. The leader forgets a track once it leaves
    /// the queue, so we do too, and announce it again if it is queued again.
    announced: HashSet<TrackId>,
    /// What we last told the player (not what it reports).
    loaded: Option<TrackId>,
    paused: bool,
    last_seek_at: Option<LocalMs>,
    /// While held: the position the player was last told to hold at. Real audio outputs
    /// report a paused position ~100-200 ms below it (mpv subtracts its output buffer),
    /// and seeking again doesn't change that, so it is not re-checked against the report.
    held_at: Option<i64>,
    next_ping_at: LocalMs,
    /// `sent_at` of pings not answered yet: a pong must echo one of them.
    pings: VecDeque<LocalMs>,
    /// When the user was last told about an ignored queue.
    warned_invalid_queue_at: Option<LocalMs>,
    /// How far ahead of the room this peer plays, to make up for its audio output's
    /// latency (e.g. Bluetooth headphones).
    output_latency_ms: i64,
    /// The latency changed: re-seek on the next report even if within the drift threshold.
    resync: bool,
    /// While playing: `reported - expected` of the latest reports since the last
    /// seek settled, newest last, at most [`DRIFT_WINDOW`].
    drift: VecDeque<i64>,
    /// How far the player's speed is from normal now, in per mille: 0 or
    /// ±[`SPEED_NUDGE_PERMILLE`].
    nudge: i64,
    /// The next full drift window is the first since a load or start: see
    /// [`SETTLE_THRESHOLD_MS`].
    settling: bool,
    /// Tracks from [`Peer::add_many`] not sent to the leader yet, in order.
    pending_adds: VecDeque<TrackRef>,
    /// A mirror of the leader's rate limit on this peer's requests (`add`, `skip`, `pause`,
    /// `resume`), so pending adds go out only as fast as the leader takes them.
    requests: Bucket,
}

impl Peer {
    pub fn new(now: LocalMs) -> Self {
        Self {
            clock: ClockSync::new(),
            queue: QueueState::default(),
            available: HashSet::new(),
            downloading: None,
            failures: HashMap::new(),
            announced: HashSet::new(),
            loaded: None,
            paused: false,
            last_seek_at: None,
            held_at: None,
            next_ping_at: now,
            pings: VecDeque::new(),
            warned_invalid_queue_at: None,
            output_latency_ms: 0,
            resync: false,
            drift: VecDeque::new(),
            nudge: 0,
            settling: false,
            pending_adds: VecDeque::new(),
            requests: Bucket::new(REQUEST_BURST, REQUEST_INTERVAL_MS, now),
        }
    }

    /// Sends a message the user asked for to the leader. Use it for every request
    /// (`add`, `skip`, `pause`, `resume`), so [`Peer::add_many`] knows what is left of the
    /// leader's rate limit.
    pub fn request(&mut self, msg: Message, now: LocalMs) -> Vec<PeerEffect> {
        if matches!(
            msg,
            Message::Add { .. } | Message::Skip | Message::Pause | Message::Resume
        ) {
            self.requests.take(now);
        }
        vec![PeerEffect::ToLeader(msg)]
    }

    /// Queues several tracks (a playlist), in order. They are sent to the leader as fast as
    /// its rate limit allows, keeping [`RESERVED_REQUESTS`] for the user's own requests, and
    /// only while the queue has room: once it is full, the rest are dropped
    /// ([`PeerEffect::QueueFull`]).
    pub fn add_many(&mut self, tracks: Vec<TrackRef>, now: LocalMs) -> Vec<PeerEffect> {
        self.pending_adds.extend(tracks);
        self.send_pending_adds(now)
    }

    /// Tracks from [`Peer::add_many`] still waiting to be sent.
    pub fn pending_adds(&self) -> usize {
        self.pending_adds.len()
    }

    fn send_pending_adds(&mut self, now: LocalMs) -> Vec<PeerEffect> {
        let mut out = Vec::new();
        while !self.pending_adds.is_empty() && self.requests.has(RESERVED_REQUESTS + 1, now) {
            if self.queue.upcoming.len() >= MAX_UPCOMING {
                let dropped = std::mem::take(&mut self.pending_adds).len();
                out.push(PeerEffect::QueueFull { dropped });
                break;
            }
            let Some(track) = self.pending_adds.pop_front() else {
                break;
            };
            self.requests.take(now);
            out.push(PeerEffect::ToLeader(Message::Add { track }));
        }
        out
    }

    pub fn output_latency(&self) -> i64 {
        self.output_latency_ms
    }

    /// Play `ms` ahead of the room (clamped to `0..=MAX_OUTPUT_LATENCY_MS`), so that sound
    /// leaving a slow output (Bluetooth: 100–300 ms) reaches the ear in sync. Takes effect
    /// on the next [`Peer::tick`], with a seek if the player is already playing.
    pub fn set_output_latency(&mut self, ms: i64) {
        let ms = ms.clamp(0, MAX_OUTPUT_LATENCY_MS);
        if ms != self.output_latency_ms {
            self.output_latency_ms = ms;
            self.resync = true;
        }
    }

    /// The speed this peer last gave its player, in per mille ([`NORMAL_SPEED`] = 1000).
    pub fn speed(&self) -> i64 {
        NORMAL_SPEED + self.nudge
    }

    pub fn download_status(&self, track: &TrackId) -> DownloadStatus {
        if self.available.contains(track) {
            DownloadStatus::Ready
        } else if self.downloading.as_ref() == Some(track) {
            DownloadStatus::Downloading
        } else {
            match self.failures.get(track) {
                Some(Failure { retry_at: None, .. }) => DownloadStatus::Failed,
                Some(f) => DownloadStatus::Retrying { failures: f.count },
                None => DownloadStatus::Queued,
            }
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
                // The host is trusted with the queue's order, not with what we download or
                // play: a queue a leader would never build is dropped whole.
                if state.version < self.queue.version {
                    return vec![];
                }
                if !is_sane(&state) {
                    let due = self
                        .warned_invalid_queue_at
                        .is_none_or(|t| now.saturating_sub(t) >= INVALID_QUEUE_WARNING_INTERVAL_MS);
                    if !due {
                        return vec![];
                    }
                    self.warned_invalid_queue_at = Some(now);
                    return vec![PeerEffect::Warning(INVALID_QUEUE_WARNING)];
                }
                self.queue = state;
                let queued: HashSet<TrackId> =
                    queued_tracks(&self.queue).map(|t| t.id.clone()).collect();
                self.announced.retain(|id| queued.contains(id));
                // A track that leaves the queue gets fresh attempts if it comes back.
                self.failures.retain(|id, _| queued.contains(id));
                let mut out = Vec::new();
                if let Some(id) = self.downloading.take_if(|id| !queued.contains(id)) {
                    out.push(PeerEffect::CancelDownload(id));
                }
                for track in queued_tracks(&self.queue) {
                    if self.available.contains(&track.id) && self.announced.insert(track.id.clone())
                    {
                        out.push(PeerEffect::ToLeader(Message::Ready {
                            track: track.id.clone(),
                        }));
                    }
                }
                out.extend(self.next_download(now));
                out
            }
            Message::Pong { sent_at, host_time } => {
                // Only answers to our own pings: a made-up `sent_at` would fake the RTT.
                if let Some(i) = self.pings.iter().position(|&t| t == sent_at) {
                    self.pings.remove(i);
                    self.clock.record(sent_at, host_time, now);
                }
                vec![]
            }
            Message::Chat { from, text } => vec![PeerEffect::Chat { from, text }],
            _ => vec![],
        }
    }

    pub fn download_finished(&mut self, track: TrackId, now: LocalMs) -> Vec<PeerEffect> {
        self.end_download(&track);
        self.failures.remove(&track);
        self.available.insert(track.clone());
        let mut out = Vec::new();
        let queued = queued_tracks(&self.queue).any(|t| t.id == track);
        if queued && self.announced.insert(track.clone()) {
            out.push(PeerEffect::ToLeader(Message::Ready { track }));
        } // else: announced when it is queued again
        out.extend(self.next_download(now));
        out
    }

    /// The download failed: retry it later (see [`DOWNLOAD_RETRY_DELAYS_MS`]) and move on
    /// to the next track meanwhile.
    pub fn download_failed(&mut self, track: TrackId, now: LocalMs) -> Vec<PeerEffect> {
        self.end_download(&track);
        if queued_tracks(&self.queue).any(|t| t.id == track) {
            let count = self.failures.get(&track).map_or(0, |f| f.count) + 1;
            let retry_at = retry_delay(count).map(|d| now + d);
            self.failures.insert(track, Failure { count, retry_at });
        }
        self.next_download(now).into_iter().collect()
    }

    fn end_download(&mut self, track: &TrackId) {
        if self.downloading.as_ref() == Some(track) {
            self.downloading = None;
        }
    }

    /// Starts the first queued track that is missing and not waiting for a retry, unless a
    /// download is already running.
    fn next_download(&mut self, now: LocalMs) -> Option<PeerEffect> {
        if self.downloading.is_some() {
            return None;
        }
        let track = queued_tracks(&self.queue)
            .find(|t| {
                !self.available.contains(&t.id)
                    && self
                        .failures
                        .get(&t.id)
                        .is_none_or(|f| f.retry_at.is_some_and(|at| at <= now))
            })?
            .clone();
        self.downloading = Some(track.id.clone());
        Some(PeerEffect::Download(track))
    }

    /// Call regularly (e.g. every 50 ms) with the position the player reports.
    /// Where the current track is in the room right now, for display: the leader's anchor
    /// read with the synced clock, not the player's report. The report jumps around every
    /// correction (right after a seek, mpv reports the target, then drops back by its
    /// output buffer), while this only moves forward while playing. `None` until the
    /// clock is synced or the track has started.
    pub fn room_position(&self, now: LocalMs) -> Option<i64> {
        let host_now = self.clock.to_host(now)?;
        let anchor = self.queue.now_playing.as_ref()?.anchor?;
        Some(anchor.position_at(host_now).max(0))
    }

    pub fn tick(&mut self, now: LocalMs, observed_position: Option<i64>) -> Vec<PeerEffect> {
        let mut out: Vec<PeerEffect> = self.next_download(now).into_iter().collect();
        out.extend(self.send_pending_adds(now));
        if now >= self.next_ping_at {
            out.push(PeerEffect::ToLeader(Message::Ping { sent_at: now }));
            if self.pings.len() == PINGS_IN_FLIGHT {
                self.pings.pop_front();
            }
            self.pings.push_back(now);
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
                // Output latency: act as if it were that much later, so this peer starts (and
                // stays) that far ahead. Holds are unaffected: a paused position is a position.
                let expected = np.anchor.map_or(Expected::Hold(0), |a| {
                    a.expected(host_now.saturating_add(self.output_latency_ms))
                });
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
            // mpv keeps its speed across files.
            out.extend(self.set_nudge(0));
            out.push(PeerEffect::Player(PlayerCmd::Load {
                track: track.clone(),
                position_ms: position,
                paused: hold,
            }));
            self.loaded = Some(track);
            self.paused = hold;
            self.held_at = hold.then_some(position);
            self.last_seek_at = Some(now);
            self.resync = false;
            self.drift.clear();
            self.settling = true;
            return out;
        }
        let pausing = hold && !self.paused;
        let starting = !hold && self.paused;
        if pausing {
            out.push(PeerEffect::Player(PlayerCmd::SetPaused(true)));
        }
        // Already told to hold here: the report can't tell us more (see `held_at`).
        let held_here = hold && !self.resync && self.held_at == Some(position);
        if !hold {
            self.held_at = None;
        }
        let steady = !hold && !starting && !self.resync;
        if !steady {
            self.drift.clear();
            out.extend(self.set_nudge(0));
            self.settling = true;
        }
        match observed_position.filter(|_| !held_here) {
            Some(observed) if steady => out.extend(self.check_drift(now, observed, position)),
            Some(observed) => {
                let tolerance = if hold || self.resync {
                    HOLD_TOLERANCE_MS
                } else {
                    LATE_START_MS
                };
                // Seeks right before starting are inaudible; after a latency change, wanted.
                let cooled_down = starting || self.resync || self.cooled_down(now);
                if observed.saturating_sub(position).saturating_abs() > tolerance && cooled_down {
                    out.push(PeerEffect::Player(PlayerCmd::Seek(position)));
                    self.last_seek_at = Some(now);
                    if hold {
                        self.held_at = Some(position);
                    }
                }
                self.resync = false;
            }
            None => {}
        }
        if starting {
            out.push(PeerEffect::Player(PlayerCmd::SetPaused(false)));
        }
        self.paused = hold;
        out
    }

    fn cooled_down(&self, now: LocalMs) -> bool {
        self.last_seek_at
            .is_none_or(|t| now - t >= SEEK_COOLDOWN_MS)
    }

    /// Sets the speed nudge, and the player's speed if it changed.
    fn set_nudge(&mut self, nudge: i64) -> Option<PeerEffect> {
        (nudge != std::mem::replace(&mut self.nudge, nudge))
            .then(|| PeerEffect::Player(PlayerCmd::SetSpeed(NORMAL_SPEED + nudge)))
    }

    /// Playing steadily: judges the highest of the last [`DRIFT_WINDOW`] reports. Further
    /// off than [`DRIFT_THRESHOLD_MS`] ([`SETTLE_THRESHOLD_MS`] on the first check after a
    /// load or start): seek. Otherwise, past [`SPEED_START_MS`]: play
    /// slightly faster or slower until within [`SPEED_STOP_MS`].
    fn check_drift(&mut self, now: LocalMs, observed: i64, position: i64) -> Vec<PeerEffect> {
        if !self.cooled_down(now) {
            return Vec::new();
        }
        if self.drift.len() == DRIFT_WINDOW {
            self.drift.pop_front();
        }
        self.drift.push_back(observed.saturating_sub(position));
        // Positive: the player is ahead.
        let Some(off) = self
            .drift
            .iter()
            .copied()
            .max()
            .filter(|_| self.drift.len() == DRIFT_WINDOW)
        else {
            return Vec::new();
        };
        let threshold = if std::mem::take(&mut self.settling) {
            SETTLE_THRESHOLD_MS
        } else {
            DRIFT_THRESHOLD_MS
        };
        if off.saturating_abs() > threshold {
            self.last_seek_at = Some(now);
            self.drift.clear();
            // The seek lands on time: back to normal speed with it.
            let mut out: Vec<_> = self.set_nudge(0).into_iter().collect();
            out.push(PeerEffect::Player(PlayerCmd::Seek(position)));
            return out;
        }
        let nudge = if off.saturating_abs() > SPEED_START_MS {
            -off.signum() * SPEED_NUDGE_PERMILLE
        } else if off.saturating_abs() < SPEED_STOP_MS || off.signum() == self.nudge.signum() {
            // Close enough, or overshot past zero: stop nudging.
            0
        } else {
            self.nudge
        };
        self.set_nudge(nudge).into_iter().collect()
    }
}

/// What a leader can send: at most [`MAX_UPCOMING`] upcoming tracks, every one
/// [acceptable](TrackRef::is_acceptable) (an allowed link, a duration up to the
/// [`MAX_TRACK_MS`] ceiling, whatever the room's limit says), a room limit a host can set,
/// and a non-negative position.
fn is_sane(queue: &QueueState) -> bool {
    queue.upcoming.len() <= MAX_UPCOMING
        && (MIN_ROOM_MAX_TRACK_MS..=MAX_TRACK_MS).contains(&queue.max_track_ms)
        && queued_tracks(queue).all(TrackRef::is_acceptable)
        && queue
            .now_playing
            .as_ref()
            .and_then(|np| np.anchor)
            .is_none_or(|a| a.position_ms >= 0)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off_then_give_up() {
        let delays: Vec<_> = (0..=5).map(retry_delay).collect();
        assert_eq!(
            delays,
            [None, Some(2_000), Some(5_000), Some(15_000), None, None]
        );
    }

    use crate::protocol::{Anchor, NowPlaying, QueueItem};

    fn item(id: &str) -> QueueItem {
        QueueItem {
            track: TrackRef {
                id: TrackId(format!("youtube:{id}")),
                url: format!("https://www.youtube.com/watch?v={id}"),
                title: id.into(),
                duration_ms: Some(1_000),
            },
            added_by: PeerId("ana".into()),
        }
    }

    fn queue(version: u64, now: &str, upcoming: &[&str]) -> QueueState {
        QueueState {
            version,
            now_playing: Some(NowPlaying {
                item: item(now),
                anchor: None,
            }),
            upcoming: upcoming.iter().map(|id| item(id)).collect(),
            ..QueueState::default()
        }
    }

    #[test]
    fn a_queue_no_leader_would_send_is_ignored() {
        let mut bad_link = queue(1, "a", &[]);
        bad_link.now_playing.as_mut().unwrap().item.track.url =
            "https://169.254.169.254/latest/meta-data".into();
        let mut live = queue(1, "a", &[]);
        live.upcoming.push(item("b"));
        live.upcoming[0].track.duration_ms = None;
        let ids: Vec<String> = (0..=MAX_UPCOMING).map(|i| i.to_string()).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let too_long = queue(1, "a", &ids);
        let mut negative = queue(1, "a", &[]);
        negative.now_playing.as_mut().unwrap().anchor = Some(Anchor {
            at: 0,
            position_ms: -1,
            paused: false,
        });
        let mut over_the_ceiling = queue(1, "a", &[]);
        over_the_ceiling.upcoming.push(item("b"));
        over_the_ceiling.upcoming[0].track.duration_ms = Some(MAX_TRACK_MS + 1);
        let mut bad_limit = queue(1, "a", &[]);
        bad_limit.max_track_ms = MAX_TRACK_MS + 1;
        let warning = [PeerEffect::Warning(INVALID_QUEUE_WARNING)];
        for bad in [
            bad_link,
            live,
            too_long,
            negative,
            over_the_ceiling,
            bad_limit,
        ] {
            let mut peer = Peer::new(0);
            assert_eq!(peer.handle(Message::Queue(bad), 0), warning);
            assert_eq!(peer.queue(), &QueueState::default());
        }
    }

    #[test]
    fn extreme_positions_do_not_overflow() {
        let mut peer = Peer::new(0);
        peer.tick(0, None);
        peer.handle(
            Message::Pong {
                sent_at: 0,
                host_time: 0,
            },
            0,
        );
        let mut q = queue(1, "a", &[]);
        q.now_playing.as_mut().unwrap().anchor = Some(Anchor {
            at: i64::MIN,
            position_ms: i64::MAX,
            paused: false,
        });
        peer.handle(Message::Queue(q), 0);
        peer.download_finished(TrackId("youtube:a".into()), 0);
        peer.tick(10, None); // loads
        for observed in [i64::MIN, -1, i64::MAX] {
            peer.tick(2_000, Some(observed));
        }
    }

    #[test]
    fn ignored_queues_are_reported_at_most_once_a_minute() {
        let mut bad = queue(1, "a", &[]);
        bad.now_playing.as_mut().unwrap().item.track.duration_ms = None;
        let mut peer = Peer::new(0);
        let mut warnings_at = Vec::new();
        for now in (0..150_000).step_by(1_000) {
            if !peer.handle(Message::Queue(bad.clone()), now).is_empty() {
                warnings_at.push(now);
            }
        }
        assert_eq!(warnings_at, [0, 60_000, 120_000]);
    }

    #[test]
    fn only_pongs_to_our_own_pings_count() {
        let mut peer = Peer::new(0);
        peer.tick(100, None); // pings with sent_at 100
        peer.handle(
            Message::Pong {
                sent_at: 50,
                host_time: 9_999,
            },
            120,
        );
        assert_eq!(peer.clock_offset(), None, "made-up sent_at");
        let pong = Message::Pong {
            sent_at: 100,
            host_time: 1_110,
        };
        peer.handle(pong.clone(), 120);
        assert_eq!(peer.clock_offset(), Some(1_000));
        // A replayed pong is ignored too.
        peer.handle(
            Message::Pong {
                sent_at: 100,
                host_time: 50_000,
            },
            121,
        );
        assert_eq!(peer.clock_offset(), Some(1_000));
    }

    #[test]
    fn a_download_is_cancelled_when_its_track_leaves_the_queue() {
        let mut peer = Peer::new(0);
        peer.handle(Message::Queue(queue(1, "a", &["b"])), 0);
        let fx = peer.handle(Message::Queue(queue(2, "b", &[])), 10);
        assert_eq!(
            fx,
            [
                PeerEffect::CancelDownload(TrackId("youtube:a".into())),
                PeerEffect::Download(item("b").track)
            ]
        );
        // A late report for the cancelled download changes nothing.
        assert_eq!(peer.download_failed(TrackId("youtube:a".into()), 20), []);
        assert_eq!(
            peer.download_status(&TrackId("youtube:b".into())),
            DownloadStatus::Downloading
        );
    }

    #[test]
    fn downloads_run_one_at_a_time_in_queue_order_and_skip_tracks_waiting_to_retry() {
        let downloads = |fx: &[PeerEffect]| -> Vec<String> {
            fx.iter()
                .filter_map(|e| match e {
                    PeerEffect::Download(t) => Some(t.id.0.trim_start_matches("youtube:").into()),
                    _ => None,
                })
                .collect()
        };
        let id = |s: &str| TrackId(format!("youtube:{s}"));

        let mut peer = Peer::new(0);
        let queue = QueueState {
            version: 1,
            now_playing: Some(NowPlaying {
                item: item("a"),
                anchor: None,
            }),
            upcoming: vec![item("b"), item("c")],
            ..QueueState::default()
        };
        assert_eq!(downloads(&peer.handle(Message::Queue(queue), 0)), ["a"]);
        assert_eq!(peer.download_status(&id("a")), DownloadStatus::Downloading);
        assert_eq!(peer.download_status(&id("b")), DownloadStatus::Queued);

        // `a` fails: `b` goes next while `a` waits 2 s.
        assert_eq!(downloads(&peer.download_failed(id("a"), 100)), ["b"]);
        let fx = peer.download_finished(id("b"), 1_000);
        assert_eq!(downloads(&fx), ["c"]);
        assert!(fx.contains(&PeerEffect::ToLeader(Message::Ready { track: id("b") })));
        assert_eq!(
            peer.download_status(&id("a")),
            DownloadStatus::Retrying { failures: 1 }
        );
        assert_eq!(
            downloads(&peer.download_finished(id("c"), 1_500)),
            [] as [&str; 0]
        );
        assert_eq!(downloads(&peer.tick(2_000, None)), [] as [&str; 0]);
        assert_eq!(downloads(&peer.tick(2_100, None)), ["a"]);
    }
}
