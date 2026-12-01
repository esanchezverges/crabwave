//! Multi-peer scenarios run through the simulated room in `common`.

mod common;

use common::{PeerSpec, Sim, track};
use crabwave_core::peer::DRIFT_THRESHOLD_MS;
use crabwave_core::protocol::{MAX_FRAME, MAX_UPCOMING, MAX_URL, Message, PeerId, TrackId};

/// Host plus two friends with skewed clocks, different latencies and download speeds.
fn room() -> Sim {
    let mut sim = Sim::new(
        "host",
        PeerSpec {
            clock_offset: 1_000_000,
            download_ms: 2_000,
            ..Default::default()
        },
    );
    sim.join(
        "ana",
        PeerSpec {
            clock_offset: 400,
            latency_ms: 40,
            download_ms: 3_000,
            ..Default::default()
        },
    );
    sim.join(
        "ben",
        PeerSpec {
            clock_offset: -250,
            latency_ms: 80,
            download_ms: 5_000,
            ..Default::default()
        },
    );
    sim.run_for(2_000); // let clocks sync
    sim
}

fn add(sim: &mut Sim, from: &str, id: &str, duration_ms: i64) {
    sim.send(
        from,
        Message::Add {
            track: track(id, duration_ms),
        },
    );
}

fn tid(id: &str) -> Option<TrackId> {
    Some(TrackId(id.into()))
}

#[test]
fn peers_start_together_despite_clock_skew() {
    let mut sim = room();
    add(&mut sim, "ana", "song", 60_000);
    sim.run_for(8_000);

    assert_eq!(sim.now_playing(), tid("song"));
    assert!(
        sim.position("host").unwrap() > 0,
        "track should have started"
    );
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

#[test]
fn late_joiner_syncs_mid_song() {
    let mut sim = room();
    add(&mut sim, "ana", "song", 120_000);
    sim.run_for(20_000);

    sim.join(
        "cat",
        PeerSpec {
            clock_offset: -5_000,
            latency_ms: 60,
            download_ms: 3_000,
            ..Default::default()
        },
    );
    sim.run_for(6_000);

    assert_eq!(sim.loaded("cat"), tid("song"));
    assert!(sim.position("cat").unwrap() > 15_000);
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

#[test]
fn drifting_player_is_corrected() {
    let mut sim = Sim::new("host", PeerSpec::default());
    sim.join(
        "fast",
        PeerSpec {
            latency_ms: 30,
            playback_rate: 1.02,
            ..Default::default()
        },
    );
    sim.run_for(2_000);
    add(&mut sim, "host", "song", 300_000);
    sim.run_for(5_000);

    // 2% fast over 60 s would be 1.2 s off without correction.
    let worst = sim.run_tracking_spread(60_000);
    assert!(worst <= DRIFT_THRESHOLD_MS + 10, "worst spread {worst}");
}

#[test]
fn pause_and_resume_keep_peers_aligned() {
    let mut sim = room();
    add(&mut sim, "ana", "song", 120_000);
    sim.run_for(15_000);

    sim.send("ben", Message::Pause);
    sim.run_for(2_000);
    let paused_at = sim.position("host").unwrap();
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
    sim.run_for(3_000);
    assert_eq!(sim.position("host"), Some(paused_at), "should stay paused");

    sim.send("ana", Message::Resume);
    sim.run_for(3_000);
    assert!(sim.position("host").unwrap() > paused_at + 2_000);
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

#[test]
fn track_end_and_skip_advance_the_queue() {
    let mut sim = room();
    add(&mut sim, "ana", "short", 5_000);
    add(&mut sim, "ben", "long", 120_000);
    sim.run_for(15_000);

    assert_eq!(sim.now_playing(), tid("long"));
    assert!(sim.position("host").unwrap() > 0);
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());

    sim.send("host", Message::Skip);
    sim.run_for(1_000);
    assert_eq!(sim.now_playing(), None);
    for p in ["host", "ana", "ben"] {
        assert_eq!(sim.loaded(p), None, "{p} should have stopped");
    }
}

#[test]
fn slow_downloader_does_not_block_the_room() {
    let mut sim = Sim::new("host", PeerSpec::default());
    sim.join(
        "ana",
        PeerSpec {
            latency_ms: 20,
            ..Default::default()
        },
    );
    sim.join(
        "slow",
        PeerSpec {
            latency_ms: 50,
            download_ms: 30_000,
            ..Default::default()
        },
    );
    sim.run_for(2_000);
    add(&mut sim, "ana", "song", 300_000);

    sim.run_for(20_000); // past the ready timeout
    assert!(
        sim.position("host").unwrap() > 0,
        "room should start without the slow peer"
    );
    assert_eq!(sim.loaded("slow"), None);

    sim.run_for(15_000); // slow peer finishes and catches up
    assert_eq!(sim.loaded("slow"), tid("song"));
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

#[test]
fn chat_is_relayed_to_everyone_with_the_real_sender() {
    let mut sim = room();
    sim.send(
        "ana",
        Message::Chat {
            from: PeerId("someone-else".into()),
            text: "hola".into(),
        },
    );
    sim.run_for(500);

    let ana = PeerId("ana".into());
    let received: Vec<_> = sim
        .chat
        .iter()
        .filter(|(_, from, text)| *from == ana && text == "hola")
        .collect();
    assert_eq!(received.len(), 3);
}

#[test]
fn re_queued_track_starts_without_waiting_for_the_ready_timeout() {
    let mut sim = room();
    add(&mut sim, "ana", "song", 5_000);
    sim.run_for(15_000);
    assert_eq!(sim.now_playing(), None, "song should have ended");

    // Everyone still has it cached; the leader forgot who was ready when it left the queue.
    add(&mut sim, "ben", "song", 5_000);
    sim.run_for(2_500);
    assert_eq!(sim.now_playing(), tid("song"));
    assert!(
        sim.position("host").unwrap() > 0,
        "should start right away, not after the ready timeout"
    );
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

#[test]
fn a_member_cannot_grow_the_queue_past_a_frame() {
    let mut sim = room();
    let mut huge = track("huge", 60_000);
    huge.url = "x".repeat(MAX_URL + 1);
    sim.send("ana", Message::Add { track: huge });
    for i in 0..MAX_UPCOMING + 10 {
        add(&mut sim, "ana", &format!("t{i}"), 60_000);
    }
    sim.run_for(8_000);

    let queue = sim.queue();
    assert_eq!(sim.now_playing(), tid("t0"), "oversized track was dropped");
    assert_eq!(queue.upcoming.len(), MAX_UPCOMING);
    let len = serde_json::to_vec(&Message::Queue(queue.clone()))
        .unwrap()
        .len();
    assert!(len <= MAX_FRAME, "{len} bytes");
    assert!(sim.position("ben").unwrap() > 0, "room keeps playing");
}

fn ids(names: &[&str]) -> Vec<PeerId> {
    names.iter().map(|n| PeerId((*n).into())).collect()
}

#[test]
fn everyone_sees_who_hosts_the_room() {
    let mut sim = room();
    sim.run_for(200);
    for name in ["host", "ana", "ben"] {
        assert_eq!(
            sim.roster_seen_by(name),
            Some((ids(&["ana", "ben", "host"]), PeerId("host".into()))),
            "{name}"
        );
    }
    sim.leave("ana");
    sim.run_for(200);
    assert_eq!(
        sim.roster_seen_by("ben"),
        Some((ids(&["ben", "host"]), PeerId("host".into())))
    );
}

#[test]
fn everyone_sees_downloads_finish_while_waiting_to_start() {
    // Downloads: host 2 s, ana 3 s, ben 5 s.
    let mut sim = room();
    add(&mut sim, "ana", "song", 60_000);
    sim.run_for(200);
    assert_eq!(sim.readiness_seen_by("ben"), Some((tid("song"), vec![])));

    sim.run_for(2_200);
    assert_eq!(
        sim.readiness_seen_by("ben"),
        Some((tid("song"), ids(&["host"])))
    );
    sim.run_for(1_000);
    for name in ["host", "ana", "ben"] {
        assert_eq!(
            sim.readiness_seen_by(name),
            Some((tid("song"), ids(&["ana", "host"]))),
            "{name}"
        );
    }
    assert_eq!(sim.queue().now_playing.as_ref().unwrap().anchor, None);

    sim.run_for(2_000);
    assert_eq!(
        sim.readiness_seen_by("ana"),
        Some((tid("song"), ids(&["ana", "ben", "host"])))
    );
    assert!(sim.queue().now_playing.as_ref().unwrap().anchor.is_some());
}

#[test]
fn late_joiner_sees_readiness_and_is_added_once_downloaded() {
    let mut sim = room();
    add(&mut sim, "host", "song", 60_000);
    sim.run_for(8_000);
    sim.join(
        "cat",
        PeerSpec {
            latency_ms: 30,
            download_ms: 1_500,
            ..Default::default()
        },
    );
    sim.run_for(200);
    assert_eq!(
        sim.readiness_seen_by("cat"),
        Some((tid("song"), ids(&["ana", "ben", "host"])))
    );
    sim.run_for(2_000);
    assert_eq!(
        sim.readiness_seen_by("host"),
        Some((tid("song"), ids(&["ana", "ben", "cat", "host"])))
    );
}

#[test]
fn readiness_follows_the_queue_and_departures() {
    let mut sim = room();
    add(&mut sim, "host", "a", 60_000);
    add(&mut sim, "host", "b", 60_000);
    sim.run_for(12_000);
    // Everyone prefetched "b", so it is fully ready the moment it becomes current.
    sim.send("host", Message::Skip);
    sim.run_for(300);
    assert_eq!(
        sim.readiness_seen_by("ben"),
        Some((tid("b"), ids(&["ana", "ben", "host"])))
    );
    sim.leave("ana");
    sim.run_for(300);
    assert_eq!(
        sim.readiness_seen_by("ben"),
        Some((tid("b"), ids(&["ben", "host"])))
    );
    sim.send("host", Message::Skip);
    sim.run_for(300);
    assert_eq!(sim.readiness_seen_by("ben"), Some((None, vec![])));
}

#[test]
fn a_chat_flood_is_throttled_without_disturbing_playback() {
    use crabwave_core::leader::{CHAT_BURST, CHAT_INTERVAL_MS, CHAT_THROTTLED};
    let mut sim = room();
    add(&mut sim, "host", "song", 60_000);
    sim.run_for(8_000);
    let start = sim.chat.len();
    // ben sends 100 messages per second for 5 s.
    for _ in 0..500 {
        sim.send(
            "ben",
            Message::Chat {
                from: PeerId("ben".into()),
                text: "spam".into(),
            },
        );
        sim.step();
    }
    let spread = sim.run_tracking_spread(3_000);
    let got = sim.chat[start..]
        .iter()
        .filter(|(to, from, _)| to.0 == "ana" && from.0 == "ben")
        .count() as i64;
    let allowed = CHAT_BURST + 5_000 / CHAT_INTERVAL_MS + 1;
    assert!(got <= allowed, "ana got {got} spam lines, limit {allowed}");
    assert!(got >= CHAT_BURST);
    assert_eq!(sim.notices_seen_by("ben"), [CHAT_THROTTLED], "warned once");
    assert!(sim.notices_seen_by("ana").is_empty());
    assert!(spread < DRIFT_THRESHOLD_MS, "spread {spread} ms");
}

#[test]
fn host_kicks_a_peer_and_the_room_stops_waiting_for_it() {
    use crabwave_core::leader::KICKED;
    let mut sim = room();
    // ben downloads slowest (5 s); kick him while everyone waits for him.
    add(&mut sim, "ana", "song", 60_000);
    sim.run_for(3_500);
    assert_eq!(sim.queue().now_playing.as_ref().unwrap().anchor, None);

    // Peers can't kick.
    sim.send(
        "ana",
        Message::Kick {
            peer: PeerId("ben".into()),
        },
    );
    sim.run_for(200);
    assert!(sim.connected("ben"));

    sim.send(
        "host",
        Message::Kick {
            peer: PeerId("ben".into()),
        },
    );
    sim.run_for(500);
    assert_eq!(sim.disconnected, ids(&["ben"]));
    assert!(!sim.connected("ben"));
    assert!(sim.queue().now_playing.as_ref().unwrap().anchor.is_some());
    assert_eq!(
        sim.roster_seen_by("ana"),
        Some((ids(&["ana", "host"]), PeerId("host".into())))
    );
    assert!(sim.run_tracking_spread(5_000) < DRIFT_THRESHOLD_MS);
    let _ = KICKED;
}

#[test]
fn a_kicked_peer_hears_why_before_it_is_cut_off() {
    use crabwave_core::leader::KICKED;
    let mut sim = room();
    sim.send(
        "host",
        Message::Kick {
            peer: PeerId("ben".into()),
        },
    );
    // ben has 80 ms latency: the notice is in flight when the leader disconnects him.
    sim.step();
    assert!(sim.connected("ben"));
    let notices = loop {
        let n = sim.notices_seen_by("ben");
        if !n.is_empty() || !sim.connected("ben") {
            break n;
        }
        sim.step();
    };
    assert_eq!(notices, [KICKED]);
    sim.run_for(200);
    assert!(!sim.connected("ben"));
}
