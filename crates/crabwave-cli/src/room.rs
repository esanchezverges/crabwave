//! A room session: runs the core [`Peer`] against the room link, yt-dlp and mpv.
//!
//! Wiring only. The leader decides what plays and when; `Peer` decides what to download
//! and what to tell the player. This loop feeds them inputs (messages, the clock, mpv's
//! position, finished downloads) and carries out their effects.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use crabwave_core::leader::MAX_CHAT_LEN;
use crabwave_core::peer::{Peer, PeerEffect};
use crabwave_core::protocol::{
    MAX_TITLE_CHARS, Message, PeerId, QueueItem, QueueState, TrackId, TrackRef, sanitize_display,
};
use crabwave_fetch::Cache;
use crabwave_mpv::{Mpv, MpvEvent};
use crabwave_net::Link;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};

use crate::input::{self, Input};
use crate::{clock, show};

/// How often the player's position is checked against where it should be.
const TICK: Duration = Duration::from_millis(50);

/// Background work finishing.
enum Done {
    Resolved {
        query: String,
        result: Result<TrackRef>,
    },
    Downloaded {
        track: TrackRef,
        result: Result<()>,
    },
}

pub async fn run(link: &mut Link) -> Result<()> {
    let cache = Cache::new(Cache::default_dir())?;
    let (mpv, mut mpv_events) = Mpv::spawn(&[]).await?;
    let result = session(link, &cache, &mpv, &mut mpv_events).await;
    mpv.quit().await;
    result
}

async fn session(
    link: &mut Link,
    cache: &Cache,
    mpv: &Mpv,
    mpv_events: &mut mpsc::UnboundedReceiver<MpvEvent>,
) -> Result<()> {
    println!(
        "you are {}. type to chat, !help for commands, /quit to leave.",
        show(&link.me)
    );
    let start = Instant::now();
    let now = || start.elapsed().as_millis() as i64;
    let mut peer = Peer::new(now());
    let mut roster: Vec<PeerId> = Vec::new();

    let (done_tx, mut done_rx) = mpsc::unbounded_channel();
    let downloads = spawn_downloader(cache.clone(), done_tx.clone());
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        let effects = tokio::select! {
            line = stdin.next_line() => {
                let line = line.context("reading stdin")?.unwrap_or_else(|| "/quit".into());
                let request = match input::parse(&line) {
                    Input::Quit => return Ok(()),
                    Input::Empty => None,
                    Input::Chat(text) => Some(Message::Chat { from: link.me.clone(), text }),
                    Input::Add(query) => {
                        println!("* searching for {query:?}…");
                        let done = done_tx.clone();
                        tokio::spawn(async move {
                            let result = crabwave_fetch::resolve(&query).await;
                            let _ = done.send(Done::Resolved { query, result });
                        });
                        None
                    }
                    Input::Skip => Some(Message::Skip),
                    Input::Pause => Some(Message::Pause),
                    Input::Resume => Some(Message::Resume),
                    Input::Queue => {
                        print_queue(peer.queue());
                        None
                    }
                    Input::Help => {
                        println!("{}", input::HELP);
                        None
                    }
                    Input::Invalid(why) => {
                        println!("* {why}");
                        None
                    }
                };
                request.map(PeerEffect::ToLeader).into_iter().collect()
            }
            msg = link.rx.recv() => match msg {
                None => {
                    println!("* disconnected from the room");
                    return Ok(());
                }
                Some(Message::Roster { peers }) => {
                    print_roster_change(&roster, &peers);
                    roster = peers;
                    vec![]
                }
                Some(msg) => {
                    let before = peer.queue().clone();
                    let effects = peer.handle(msg, now());
                    for line in queue_changes(&before, peer.queue()) {
                        println!("{line}");
                    }
                    effects
                }
            },
            Some(done) = done_rx.recv() => match done {
                Done::Resolved { result: Ok(track), .. } => {
                    vec![PeerEffect::ToLeader(Message::Add { track })]
                }
                Done::Resolved { query, result: Err(e) } => {
                    println!("* could not find {query:?}: {e:#}");
                    vec![]
                }
                Done::Downloaded { track, result: Ok(()) } => peer.download_finished(track.id),
                Done::Downloaded { track, result: Err(e) } => {
                    println!("* could not download {}: {e:#}", title(&track));
                    vec![]
                }
            },
            _ = tick.tick() => {
                let position = mpv.position_ms().await?;
                peer.tick(now(), position)
            }
            event = mpv_events.recv() => match event {
                None => bail!("mpv exited"),
                Some(MpvEvent::EndFile { reason }) if reason == "error" => {
                    println!("* mpv could not play the track");
                    vec![]
                }
                Some(_) => vec![],
            },
        };

        for effect in effects {
            match effect {
                PeerEffect::ToLeader(msg) => link
                    .tx
                    .send(msg)
                    .await
                    .context("disconnected from the room")?,
                PeerEffect::Download(track) => {
                    let _ = downloads.send(track);
                }
                PeerEffect::Player(cmd) => {
                    if let Err(e) = mpv.apply(cmd, |id: &TrackId| cache.find(id)).await {
                        println!("* player: {e:#}");
                    }
                }
                PeerEffect::Chat { from, text } => {
                    println!(
                        "[{}] {}",
                        show(&from),
                        sanitize_display(&text, MAX_CHAT_LEN)
                    );
                }
            }
        }
    }
}

/// Downloads one track at a time, in the order `Peer` asked for them (current track first).
fn spawn_downloader(
    cache: Cache,
    done: mpsc::UnboundedSender<Done>,
) -> mpsc::UnboundedSender<TrackRef> {
    let (tx, mut rx) = mpsc::unbounded_channel::<TrackRef>();
    tokio::spawn(async move {
        while let Some(track) = rx.recv().await {
            let result = cache.download(&track).await.map(drop);
            if done.send(Done::Downloaded { track, result }).is_err() {
                break;
            }
        }
    });
    tx
}

fn print_roster_change(before: &[PeerId], after: &[PeerId]) {
    if before.is_empty() {
        let names: Vec<String> = after.iter().map(show).collect();
        println!("* in the room: {}", names.join(", "));
        return;
    }
    for p in after.iter().filter(|p| !before.contains(p)) {
        println!("* {} joined", show(p));
    }
    for p in before.iter().filter(|p| !after.contains(p)) {
        println!("* {} left", show(p));
    }
}

fn print_queue(queue: &QueueState) {
    match &queue.now_playing {
        None => println!("* nothing playing. !add <url or search terms> to start"),
        Some(np) => {
            let state = match np.anchor {
                None => "waiting for downloads",
                Some(a) if a.paused => "paused",
                Some(_) => "playing",
            };
            println!("♪ {} ({state})", describe(&np.item));
        }
    }
    for (i, item) in queue.upcoming.iter().enumerate() {
        println!("  {}. {}", i + 1, describe(item));
    }
}

/// Lines announcing what changed between two queue states (new tracks, track changes,
/// pause/resume). Empty if nothing visible changed.
fn queue_changes(before: &QueueState, after: &QueueState) -> Vec<String> {
    let mut out = Vec::new();

    // Tracks only join at the end and leave from the front, so anything in `after` that
    // can't be matched against `before` is new.
    let mut old: Vec<&QueueItem> = queued(before).collect();
    let now_item = after.now_playing.as_ref().map(|np| &np.item);
    for item in queued(after) {
        if let Some(i) = old.iter().position(|o| *o == item) {
            old.remove(i);
        } else if Some(item) != now_item {
            out.push(format!(
                "+ {} queued by {}",
                describe_track(&item.track),
                show(&item.added_by)
            ));
        }
    }

    match (&before.now_playing, &after.now_playing) {
        // A new track is current: a different item, or the same one queued again
        // (its anchor is reset while it waits for downloads).
        (b, Some(a))
            if b.as_ref()
                .is_none_or(|b| b.item != a.item || (b.anchor.is_some() && a.anchor.is_none())) =>
        {
            out.push(format!("♪ now playing: {}", describe(&a.item)));
        }
        (Some(_), None) => out.push("♪ queue finished".into()),
        (Some(b), Some(a)) => match (b.anchor, a.anchor) {
            (Some(b), Some(a)) if !b.paused && a.paused => out.push("⏸ paused".into()),
            (Some(b), Some(a)) if b.paused && !a.paused => out.push("▶ resumed".into()),
            _ => {}
        },
        (None, _) => {} // covered by the first arm
    }
    out
}

fn queued(queue: &QueueState) -> impl Iterator<Item = &QueueItem> {
    queue
        .now_playing
        .iter()
        .map(|np| &np.item)
        .chain(&queue.upcoming)
}

fn describe(item: &QueueItem) -> String {
    format!(
        "{} · added by {}",
        describe_track(&item.track),
        show(&item.added_by)
    )
}

fn describe_track(track: &TrackRef) -> String {
    let length = track.duration_ms.map_or_else(|| "live".into(), clock);
    format!("{} [{length}]", title(track))
}

fn title(track: &TrackRef) -> String {
    sanitize_display(&track.title, MAX_TITLE_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabwave_core::protocol::{Anchor, NowPlaying};

    fn item(id: &str) -> QueueItem {
        QueueItem {
            track: TrackRef {
                id: TrackId(id.into()),
                url: format!("https://example.com/{id}"),
                title: id.into(),
                duration_ms: Some(61_000),
            },
            added_by: PeerId("ana".into()),
        }
    }

    fn state(now: Option<(&str, Option<bool>)>, upcoming: &[&str]) -> QueueState {
        QueueState {
            version: 0,
            now_playing: now.map(|(id, paused)| NowPlaying {
                item: item(id),
                anchor: paused.map(|paused| Anchor {
                    at: 0,
                    position_ms: 0,
                    paused,
                }),
            }),
            upcoming: upcoming.iter().map(|id| item(id)).collect(),
        }
    }

    #[test]
    fn first_track_is_announced_as_now_playing_only() {
        let lines = queue_changes(&state(None, &[]), &state(Some(("a", None)), &[]));
        assert_eq!(lines, ["♪ now playing: a [1:01] · added by ana"]);
    }

    #[test]
    fn added_tracks_are_announced() {
        let before = state(Some(("a", Some(false))), &["b"]);
        let after = state(Some(("a", Some(false))), &["b", "b", "c"]);
        assert_eq!(
            queue_changes(&before, &after),
            ["+ b [1:01] queued by ana", "+ c [1:01] queued by ana"]
        );
    }

    #[test]
    fn track_changes_and_pauses_are_announced() {
        let playing = state(Some(("a", Some(false))), &["b"]);
        let paused = state(Some(("a", Some(true))), &["b"]);
        assert_eq!(queue_changes(&playing, &paused), ["⏸ paused"]);
        assert_eq!(queue_changes(&paused, &playing), ["▶ resumed"]);

        let next = state(Some(("b", None)), &[]);
        assert_eq!(
            queue_changes(&playing, &next),
            ["♪ now playing: b [1:01] · added by ana"]
        );
        // The start of the current track (anchor set) is not news.
        assert!(queue_changes(&next, &state(Some(("b", Some(false))), &[])).is_empty());
        assert_eq!(
            queue_changes(&next, &state(None, &[])),
            ["♪ queue finished"]
        );
    }

    #[test]
    fn same_track_queued_twice_is_announced_when_it_plays_again() {
        let first = state(Some(("a", Some(false))), &["a"]);
        let again = state(Some(("a", None)), &[]);
        assert_eq!(
            queue_changes(&first, &again),
            ["♪ now playing: a [1:01] · added by ana"]
        );
    }
}
