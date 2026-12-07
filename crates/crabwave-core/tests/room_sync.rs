//! Multi-peer scenarios run through the simulated room in `common`.

mod common;

use common::{PeerSpec, Sim, track};
use crabwave_core::leader::{REQUEST_BURST, REQUESTS_THROTTLED, START_LEAD_MS};
use crabwave_core::peer::{DRIFT_THRESHOLD_MS, DownloadStatus, NORMAL_SPEED, SPEED_START_MS};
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
    Some(TrackId(format!("youtube:{id}")))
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
    sim.run_for(1_000);
    // One per second, under the request rate limit.
    for i in 0..MAX_UPCOMING + 10 {
        add(&mut sim, "ana", &format!("t{i}"), 120_000);
        sim.run_for(1_000);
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

// ---- output latency (`--offset`) ----

/// Host plus `ana`, whose headphones add `device_ms` of latency.
fn room_with_slow_headphones(device_ms: i64) -> Sim {
    let mut sim = Sim::new("host", PeerSpec::default());
    sim.join(
        "ana",
        PeerSpec {
            clock_offset: 3_000,
            latency_ms: 40,
            output_latency_ms: device_ms,
            ..Default::default()
        },
    );
    sim.run_for(2_000);
    sim
}

fn lead(sim: &Sim) -> i64 {
    sim.position("ana").unwrap() - sim.position("host").unwrap()
}

#[test]
fn output_latency_makes_a_slow_device_heard_in_sync() {
    let mut sim = room_with_slow_headphones(200);
    sim.set_output_latency("ana", 200);
    add(&mut sim, "host", "song", 120_000);
    sim.run_for(6_000);

    assert!(
        sim.position("host").unwrap() > 0,
        "track should have started"
    );
    assert!(
        (lead(&sim) - 200).abs() <= 20,
        "ana leads by {}",
        lead(&sim)
    );
    assert!(
        sim.heard_spread().unwrap() <= 20,
        "{:?}",
        sim.heard_spread()
    );

    // Without the setting, the same device is heard 200 ms late.
    let mut sim = room_with_slow_headphones(200);
    add(&mut sim, "host", "song", 120_000);
    sim.run_for(6_000);
    assert!(sim.spread().unwrap() <= 20);
    assert!(sim.heard_spread().unwrap() >= 180);
}

#[test]
fn changing_the_output_latency_while_playing_applies_at_once() {
    let mut sim = room_with_slow_headphones(150);
    add(&mut sim, "host", "song", 120_000);
    sim.run_for(6_000);
    assert!(lead(&sim).abs() <= 20);

    // Below the drift threshold, so only the explicit resync moves the player.
    sim.set_output_latency("ana", 150);
    sim.run_for(100);
    assert!(
        (lead(&sim) - 150).abs() <= 20,
        "ana leads by {}",
        lead(&sim)
    );
    assert_eq!(sim.peer("ana").output_latency(), 150);

    sim.set_output_latency("ana", 0);
    sim.run_for(100);
    assert!(lead(&sim).abs() <= 20, "ana leads by {}", lead(&sim));
}

#[test]
fn output_latency_is_clamped() {
    let mut sim = room_with_slow_headphones(0);
    sim.set_output_latency("ana", 5_000);
    assert_eq!(sim.peer("ana").output_latency(), 1_000);
    sim.set_output_latency("ana", -300);
    assert_eq!(sim.peer("ana").output_latency(), 0);
}

#[test]
fn a_peer_with_output_latency_is_still_drift_corrected() {
    let mut sim = Sim::new("host", PeerSpec::default());
    sim.join(
        "fast",
        PeerSpec {
            latency_ms: 30,
            playback_rate: 1.02,
            output_latency_ms: 250,
            ..Default::default()
        },
    );
    sim.set_output_latency("fast", 250);
    sim.run_for(2_000);
    add(&mut sim, "host", "song", 300_000);
    sim.run_for(5_000);

    let mut worst = 0;
    for _ in 0..600 {
        sim.run_for(100);
        worst = worst.max(sim.heard_spread().unwrap());
    }
    assert!(
        worst <= DRIFT_THRESHOLD_MS + 10,
        "worst heard spread {worst}"
    );
}

#[test]
fn pause_holds_everyone_at_the_same_spot_and_resume_restores_the_lead() {
    let mut sim = room_with_slow_headphones(200);
    sim.set_output_latency("ana", 200);
    add(&mut sim, "host", "song", 120_000);
    sim.run_for(10_000);

    sim.send("host", Message::Pause);
    sim.run_for(2_000);
    // Paused, nothing is heard: everyone holds the leader's position exactly.
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
    let paused_at = sim.position("host").unwrap();
    let ana_paused_at = sim.position("ana");
    sim.run_for(2_000);
    assert_eq!(sim.position("ana"), ana_paused_at, "should stay paused");

    sim.send("ana", Message::Resume);
    sim.run_for(2_000);
    assert!(sim.position("host").unwrap() > paused_at + 1_000);
    assert!(
        (lead(&sim) - 200).abs() <= 20,
        "ana leads by {}",
        lead(&sim)
    );
}

#[test]
fn an_output_latency_longer_than_the_resume_lead_still_starts_ahead() {
    // Resume is scheduled only RESUME_LEAD_MS (500) ahead, so with 600 ms of latency the
    // anchor arrives after this peer should already have started.
    let mut sim = room_with_slow_headphones(600);
    sim.set_output_latency("ana", 600);
    add(&mut sim, "host", "song", 120_000);
    sim.run_for(10_000);
    assert!(
        (lead(&sim) - 600).abs() <= 20,
        "ana leads by {}",
        lead(&sim)
    );

    sim.send("host", Message::Pause);
    sim.run_for(2_000);
    sim.send("host", Message::Resume);
    sim.run_for(600);
    assert!(
        (lead(&sim) - 600).abs() <= 20,
        "ana leads by {}",
        lead(&sim)
    );
    assert!(sim.heard_spread().unwrap() <= 20);
}

// ---- downloads ----

#[test]
fn a_failed_download_is_retried_with_backoff() {
    let mut sim = room();
    sim.fail_downloads("ana", "song", 2);
    add(&mut sim, "host", "song", 120_000);

    // ana: 3 s download fails, 2 s wait, fails again, 5 s wait, then succeeds (3 s).
    sim.run_for(5_000);
    assert_eq!(sim.download_attempts("ana", "song"), 1);
    assert_eq!(
        sim.peer("ana")
            .download_status(&TrackId("youtube:song".into())),
        DownloadStatus::Retrying { failures: 1 }
    );
    sim.run_for(15_000);
    assert_eq!(sim.download_attempts("ana", "song"), 3);
    assert_eq!(
        sim.peer("ana")
            .download_status(&TrackId("youtube:song".into())),
        DownloadStatus::Ready
    );
    // The room started without ana (ready timeout); ana catches up.
    sim.run_for(2_000);
    assert_eq!(sim.loaded("ana"), tid("song"));
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

#[test]
fn a_download_that_keeps_failing_is_given_up_and_later_tracks_still_download() {
    let mut sim = room();
    sim.fail_downloads("ana", "broken", 100);
    add(&mut sim, "host", "broken", 60_000);
    add(&mut sim, "host", "next", 60_000);
    sim.run_for(60_000);

    // 1 try + 3 retries, then nothing more.
    assert_eq!(sim.download_attempts("ana", "broken"), 4);
    let status = |s: &Sim, t: &str| {
        s.peer("ana")
            .download_status(&TrackId(format!("youtube:{t}")))
    };
    assert_eq!(status(&sim, "broken"), DownloadStatus::Failed);
    // `next` was fetched while `broken` waited for its retries.
    assert_eq!(status(&sim, "next"), DownloadStatus::Ready);
    assert_eq!(sim.download_attempts("ana", "next"), 1);

    // The room plays on; ana sits this one out, then joins in for the next track.
    assert_eq!(sim.now_playing(), tid("broken"));
    assert_eq!(sim.loaded("ana"), None);
    sim.send("host", Message::Skip);
    sim.run_for(3_000);
    assert_eq!(sim.now_playing(), tid("next"));
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());

    // Queued again, it gets a fresh set of attempts.
    sim.fail_downloads("ana", "broken", 0);
    add(&mut sim, "ben", "broken", 60_000);
    sim.run_for(5_000);
    assert_eq!(sim.download_attempts("ana", "broken"), 5);
    assert_eq!(status(&sim, "broken"), DownloadStatus::Ready);
}

#[test]
fn the_next_track_downloads_while_the_current_one_plays_so_skip_is_instant() {
    let mut sim = room();
    add(&mut sim, "ana", "first", 300_000);
    add(&mut sim, "ana", "second", 300_000);
    add(&mut sim, "ana", "third", 300_000);
    sim.run_for(20_000);

    assert_eq!(sim.now_playing(), tid("first"));
    for p in ["host", "ana", "ben"] {
        assert_eq!(
            sim.peer(p)
                .download_status(&TrackId("youtube:second".into())),
            DownloadStatus::Ready,
            "{p} should have prefetched the next track"
        );
        // One at a time, current track first.
        assert_eq!(sim.max_parallel_downloads(p), 1, "{p}");
    }

    sim.send("host", Message::Skip);
    // Everyone already has it: it starts after the start lead, not after downloads.
    sim.run_for(START_LEAD_MS + 200);
    assert_eq!(sim.now_playing(), tid("second"));
    assert!(sim.position("host").unwrap() > 0, "should already play");
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

#[test]
fn a_track_leaving_the_queue_cancels_its_download_and_frees_the_slot() {
    let mut sim = room();
    add(&mut sim, "ana", "first", 300_000);
    add(&mut sim, "ana", "second", 300_000);
    // ben takes 5 s per download; skip `first` while ben is still fetching it.
    sim.run_for(1_000);
    assert_eq!(
        sim.peer("ben")
            .download_status(&TrackId("youtube:first".into())),
        DownloadStatus::Downloading
    );
    sim.send("host", Message::Skip);
    sim.run_for(500);

    assert_eq!(
        sim.cancelled_downloads("ben"),
        [TrackId("youtube:first".into())]
    );
    assert_eq!(
        sim.peer("ben")
            .download_status(&TrackId("youtube:second".into())),
        DownloadStatus::Downloading,
        "the next track starts at once instead of waiting for the skipped one"
    );
    sim.run_for(8_000);
    assert_eq!(sim.now_playing(), tid("second"));
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
    assert_eq!(sim.max_parallel_downloads("ben"), 1);
}

#[test]
fn a_pause_resume_flood_does_not_swamp_a_slow_honest_peer() {
    let mut sim = Sim::new("host", PeerSpec::default());
    sim.join(
        "mallory",
        PeerSpec {
            latency_ms: 20,
            ..Default::default()
        },
    );
    // A slow link: 2 kB/s.
    sim.join(
        "slow",
        PeerSpec {
            latency_ms: 80,
            bandwidth: Some(2),
            ..Default::default()
        },
    );
    sim.run_for(2_000);
    // A full queue makes every queue message big.
    for i in 0..=MAX_UPCOMING {
        add(&mut sim, "host", &format!("track{i}"), 600_000);
        sim.run_for(1_000);
    }
    sim.run_for(30_000); // let the slow link catch up
    let queue_bytes = serde_json::to_vec(&Message::Queue(sim.queue().clone()))
        .unwrap()
        .len();
    assert!(queue_bytes > 4_000, "{queue_bytes} bytes");

    // 100 pause/resume per second for 5 s.
    for i in 0..500 {
        let msg = if i % 2 == 0 {
            Message::Pause
        } else {
            Message::Resume
        };
        sim.send("mallory", msg);
        sim.step();
    }
    sim.run_for(30_000);

    assert!(sim.too_slow.is_empty(), "dropped: {:?}", sim.too_slow);
    // Without the limit, ~500 queue messages would pile up for the slow peer.
    let outbox = sim.max_outbox("slow");
    assert!(
        outbox <= 2 * REQUEST_BURST as usize + 10,
        "slow peer outbox {outbox}"
    );
    assert_eq!(
        sim.notices_seen_by("mallory"),
        [REQUESTS_THROTTLED.to_string()]
    );
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

const HOUR_MS: i64 = 60 * 60 * 1000;

#[test]
fn tracks_up_to_the_room_limit_play_and_longer_ones_are_refused_with_a_reason() {
    use crabwave_core::protocol::DEFAULT_ROOM_MAX_TRACK_MS;
    let mut sim = room();
    assert_eq!(sim.queue().max_track_ms, DEFAULT_ROOM_MAX_TRACK_MS);
    // A 2 h mix fits the default 3 h: everyone downloads and plays it.
    add(&mut sim, "ana", "mix", 2 * HOUR_MS);
    sim.run_for(8_000);
    assert_eq!(sim.now_playing(), tid("mix"));
    for name in ["host", "ana", "ben"] {
        assert_eq!(sim.loaded(name), tid("mix"), "{name}");
    }
    assert!(sim.run_tracking_spread(5_000) < DRIFT_THRESHOLD_MS);

    // 4 h is over the room's limit: dropped, and only the sender hears why.
    add(&mut sim, "ben", "marathon", 4 * HOUR_MS);
    sim.run_for(500);
    assert!(sim.queue().upcoming.is_empty());
    let notices = sim.notices_seen_by("ben");
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("at most 3 h"), "{notices:?}");
    assert!(sim.notices_seen_by("ana").is_empty());
}

#[test]
fn the_host_sets_the_track_limit_for_everyone() {
    use crabwave_core::protocol::MAX_TRACK_MS;
    let mut sim = room();
    let limit_seen =
        |sim: &Sim| ["host", "ana", "ben"].map(|name| sim.peer(name).queue().max_track_ms);
    add(&mut sim, "ana", "mix", 2 * HOUR_MS);
    sim.run_for(500);

    // Only the host can change it.
    sim.send("ana", Message::MaxLength { ms: 10 * HOUR_MS });
    sim.run_for(500);
    assert_eq!(limit_seen(&sim), [3 * HOUR_MS; 3]);

    // Lowering it reaches everyone; what is queued already stays.
    sim.send("host", Message::MaxLength { ms: 20 * 60_000 });
    sim.run_for(500);
    assert_eq!(limit_seen(&sim), [20 * 60_000; 3]);
    assert_eq!(sim.now_playing(), tid("mix"));
    add(&mut sim, "ben", "long-song", 25 * 60_000);
    sim.run_for(500);
    assert!(sim.queue().upcoming.is_empty());
    assert!(sim.notices_seen_by("ben")[0].contains("at most 20 min"));

    // Raising it lets longer tracks in, up to the ceiling every peer enforces.
    sim.send("host", Message::MaxLength { ms: 5 * HOUR_MS });
    sim.run_for(500);
    add(&mut sim, "ben", "set", 4 * HOUR_MS);
    sim.run_for(500);
    assert_eq!(sim.queue().upcoming.len(), 1);

    // Limits outside 1 min to 12 h are ignored.
    for ms in [MAX_TRACK_MS + 1, 59_999, 0, -1] {
        sim.send("host", Message::MaxLength { ms });
    }
    sim.run_for(500);
    assert_eq!(limit_seen(&sim), [5 * HOUR_MS; 3]);
}

#[test]
fn a_playlist_is_queued_whole_in_order_without_hitting_the_rate_limit() {
    let mut sim = room();
    let tracks: Vec<_> = (0..20).map(|i| track(&format!("p{i}"), 120_000)).collect();
    sim.add_many("ana", tracks);
    // Halfway through, ana pauses and resumes: her own requests still go through.
    sim.run_for(8_000);
    assert!(sim.peer("ana").pending_adds() > 0, "still trickling in");
    sim.request("ana", Message::Pause);
    sim.run_for(500);
    assert!(
        sim.queue()
            .now_playing
            .as_ref()
            .unwrap()
            .anchor
            .unwrap()
            .paused
    );
    sim.request("ana", Message::Resume);
    sim.run_for(25_000);

    let queued: Vec<_> = sim
        .queue()
        .now_playing
        .iter()
        .map(|np| &np.item)
        .chain(&sim.queue().upcoming)
        .map(|item| item.track.id.0.clone())
        .collect();
    let expected: Vec<_> = (0..20).map(|i| format!("youtube:p{i}")).collect();
    assert_eq!(queued, expected);
    assert_eq!(sim.peer("ana").pending_adds(), 0);
    assert!(
        sim.notices_seen_by("ana").is_empty(),
        "{:?}",
        sim.notices_seen_by("ana")
    );
    assert!(
        !sim.queue()
            .now_playing
            .as_ref()
            .unwrap()
            .anchor
            .unwrap()
            .paused
    );
    assert!(sim.position("ben").unwrap() > 0, "room keeps playing");
}

#[test]
fn a_playlist_longer_than_the_queue_stops_when_it_is_full() {
    let mut sim = room();
    let tracks: Vec<_> = (0..MAX_UPCOMING + 10)
        .map(|i| track(&format!("p{i}"), 120_000))
        .collect();
    sim.add_many("ana", tracks);
    sim.run_for(60_000);

    // One plays, MAX_UPCOMING wait; the rest are dropped, and ana is told how many.
    assert_eq!(sim.queue().upcoming.len(), MAX_UPCOMING);
    assert_eq!(sim.peer("ana").pending_adds(), 0);
    let dropped: usize = sim.queue_full.iter().map(|(_, n)| n).sum();
    assert_eq!(sim.queue_full.len(), 1, "{:?}", sim.queue_full);
    assert!((8..=9).contains(&dropped), "dropped {dropped}");
    assert!(sim.notices_seen_by("ana").is_empty());
}

#[test]
fn a_paused_player_that_reports_low_is_not_seeked_every_second() {
    // Like mpv on PulseAudio: paused, it reports ~110 ms below where it was told to hold,
    // and seeking again doesn't change that. Re-seeking every second was a loop.
    let lagging = PeerSpec {
        paused_report_lag_ms: 110,
        ..Default::default()
    };
    let mut sim = Sim::new("host", lagging);
    sim.join("ana", lagging);
    sim.run_for(2_000);
    add(&mut sim, "host", "song", 120_000);
    sim.run_for(10_000);

    sim.send("host", Message::Pause);
    sim.run_for(1_000);
    let seeks = (sim.seeks("host"), sim.seeks("ana"));
    sim.run_for(10_000);
    assert_eq!(
        (sim.seeks("host"), sim.seeks("ana")),
        seeks,
        "re-seeked while held"
    );
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());

    sim.send("ana", Message::Resume);
    sim.run_for(3_000);
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

#[test]
fn the_shown_position_only_moves_forward_while_the_player_is_corrected() {
    // A player 2% fast outruns the speed nudge and is seeked back about once a minute;
    // what the screen shows (the room's position) must not follow it back.
    let mut sim = room();
    sim.join(
        "fast",
        PeerSpec {
            playback_rate: 1.02,
            ..Default::default()
        },
    );
    add(&mut sim, "ana", "song", 300_000);
    sim.run_for(12_000);
    let (mut shown, mut played) = (sim.room_position("fast"), sim.position("fast"));
    let mut player_went_back = false;
    for _ in 0..15_000 {
        sim.step();
        let (now_shown, now_played) = (sim.room_position("fast"), sim.position("fast"));
        assert!(
            now_shown >= shown,
            "shown went back: {shown:?} -> {now_shown:?}"
        );
        player_went_back |= now_played < played;
        (shown, played) = (now_shown, now_played);
    }
    assert!(
        player_went_back,
        "the scenario should make the player seek back"
    );
    assert!(sim.seeks("fast") >= 2);
}

/// Seeks `name` makes over `ms` of steady playback.
fn seeks_during(sim: &mut Sim, name: &str, ms: i64) -> usize {
    let before = sim.seeks(name);
    sim.run_for(ms);
    sim.seeks(name) - before
}

#[test]
fn a_player_that_reports_behind_while_playing_is_not_seeked() {
    // Like mpv on a slow output (Bluetooth): after each seek it reports the target, then
    // drops back by its latency and stays there. Seeking can't fix that and used to loop,
    // heard as stutter. Nudging the speed can: the player ends up ahead by its lag, so
    // what it reports (what is heard) is on time.
    let lagging = PeerSpec {
        playing_report_lag_ms: 300,
        ..Default::default()
    };
    let mut sim = Sim::new("host", lagging);
    sim.join("ana", PeerSpec::default());
    sim.run_for(2_000);
    add(&mut sim, "host", "song", 300_000);
    sim.run_for(5_000);

    // 300 ms at 0.5 %: about a minute.
    assert_eq!(seeks_during(&mut sim, "host", 90_000), 0, "seeked");
    assert_eq!(sim.peer("host").speed(), NORMAL_SPEED, "still nudging");
    let ahead = sim.position("host").unwrap() - sim.position("ana").unwrap();
    assert!((ahead - 300).abs() <= 30, "host ahead by {ahead}");

    // Nothing more to do: no more speed changes.
    let changes = sim.speed_changes("host");
    assert_eq!(seeks_during(&mut sim, "host", 60_000), 0);
    assert_eq!(sim.speed_changes("host"), changes);
}

#[test]
fn a_player_whose_reports_swing_is_not_corrected() {
    // mpv's position on a real output steps as its buffer refills: single reports can be
    // 300 ms low even though the music is on time.
    let jittery = PeerSpec {
        report_jitter_ms: 300,
        ..Default::default()
    };
    let mut sim = Sim::new("host", jittery);
    sim.join("ana", jittery);
    sim.run_for(2_000);
    add(&mut sim, "host", "song", 300_000);
    sim.run_for(5_000);

    let changes = (sim.speed_changes("host"), sim.speed_changes("ana"));
    assert_eq!(seeks_during(&mut sim, "host", 60_000), 0);
    assert_eq!(seeks_during(&mut sim, "ana", 60_000), 0);
    assert_eq!(
        (sim.speed_changes("host"), sim.speed_changes("ana")),
        changes
    );
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
}

#[test]
fn a_slightly_fast_player_is_kept_in_sync_without_seeks() {
    // 0.2 % fast (real sound cards are off by far less): without correction 600 ms off
    // after 5 min. Nudging the speed keeps it close, with no audible seek.
    let mut sim = Sim::new("host", PeerSpec::default());
    sim.join(
        "fast",
        PeerSpec {
            latency_ms: 30,
            playback_rate: 1.002,
            report_jitter_ms: 100,
            ..Default::default()
        },
    );
    sim.run_for(2_000);
    add(&mut sim, "host", "song", 600_000);
    sim.run_for(5_000);

    let seeks = sim.seeks("fast");
    let worst = sim.run_tracking_spread(300_000);
    assert_eq!(sim.seeks("fast"), seeks, "seeked");
    assert!(worst <= SPEED_START_MS + 30, "worst spread {worst}");
    assert!(sim.speed_changes("fast") >= 4, "never nudged");
}
