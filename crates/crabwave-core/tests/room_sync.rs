//! Multi-peer scenarios run through the simulated room in `common`.

mod common;

use common::{PeerSpec, Sim, track};
use crabwave_core::leader::START_LEAD_MS;
use crabwave_core::peer::{DRIFT_THRESHOLD_MS, DownloadStatus};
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
        sim.peer("ana").download_status(&TrackId("song".into())),
        DownloadStatus::Retrying { failures: 1 }
    );
    sim.run_for(15_000);
    assert_eq!(sim.download_attempts("ana", "song"), 3);
    assert_eq!(
        sim.peer("ana").download_status(&TrackId("song".into())),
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
    let status = |s: &Sim, t: &str| s.peer("ana").download_status(&TrackId(t.into()));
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
            sim.peer(p).download_status(&TrackId("second".into())),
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
        sim.peer("ben").download_status(&TrackId("first".into())),
        DownloadStatus::Downloading
    );
    sim.send("host", Message::Skip);
    sim.run_for(500);

    assert_eq!(sim.cancelled_downloads("ben"), [TrackId("first".into())]);
    assert_eq!(
        sim.peer("ben").download_status(&TrackId("second".into())),
        DownloadStatus::Downloading,
        "the next track starts at once instead of waiting for the skipped one"
    );
    sim.run_for(8_000);
    assert_eq!(sim.now_playing(), tid("second"));
    assert!(sim.spread().unwrap() <= 20, "spread {:?}", sim.spread());
    assert_eq!(sim.max_parallel_downloads("ben"), 1);
}
