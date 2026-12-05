//! A room session: runs the core [`Peer`] against the room link, yt-dlp and mpv, and
//! shows it all through an [`App`]: drawn as a TUI, or printed line by line (`--plain`).
//!
//! Wiring only. The leader decides what plays and when; `Peer` decides what to download
//! and what to tell the player; `App` decides what the screen shows. This loop feeds them
//! inputs (messages, keys, the clock, mpv's position, finished downloads) and carries out
//! their effects.

use std::io::Write;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use crabwave_core::leader::MAX_CHAT_LEN;
use crabwave_core::link;
use crabwave_core::peer::{DownloadStatus, Peer, PeerEffect, retry_delay};
use crabwave_core::protocol::{Message, PeerId, QueueState, TrackId, TrackRef, sanitize_display};
use crabwave_fetch::{Cache, MAX_CACHE_BYTES, Playlist};
use crabwave_mpv::{Mpv, MpvEvent};
use crabwave_net::Link;
use crossterm::event::{self, Event, KeyEvent};
use ratatui::DefaultTerminal;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::time::{Instant, MissedTickBehavior};

use crate::app::{Action, App, title};
use crate::input::{self, Input};
use crate::{show, ui};

/// How often the player's position is checked against where it should be (and the TUI
/// redrawn).
const TICK: Duration = Duration::from_millis(50);

pub struct Options {
    /// The ticket to show with `/ticket`.
    pub ticket: String,
    pub is_host: bool,
    /// Line-based output instead of the TUI.
    pub plain: bool,
    /// Output latency compensation to start with (`--offset`).
    pub offset_ms: i64,
    /// Host only: the room's track length limit (`--max-length`), if not the default.
    pub max_length_ms: Option<i64>,
}

/// Background work finishing.
enum Done {
    Resolved {
        query: String,
        result: Result<TrackRef>,
    },
    /// A playlist was read. `video`: the link named a video in it, which is queued on its
    /// own; the rest of the playlist is offered (`!yes`).
    Listed {
        video: Option<TrackId>,
        result: Result<Playlist>,
    },
    Downloaded {
        track: TrackRef,
        result: Result<()>,
    },
}

/// What the user did.
enum UserEvent {
    /// `--plain`: a line from stdin; `None` at end of input.
    Line(Option<String>),
    /// TUI: a key press.
    Key(KeyEvent),
    /// TUI: the terminal was resized.
    Resize,
}

pub async fn run(link: &mut Link, options: Options) -> Result<()> {
    let cache = Cache::new(Cache::default_dir())?;
    // Before mpv: a child process mustn't be holding a copy of the lock while we check it.
    let (_session, cleared) = cache.start_session()?;
    let (mpv, mut mpv_events) = Mpv::spawn(&[]).await?;
    let result = async {
        // Entered only once mpv runs, so startup errors print normally. Dropping `screen`
        // restores the terminal, also on error; ratatui's panic hook covers panics.
        let (mut screen, user) = Screen::start(options.plain)?;
        let mut app = App::new(link.me.clone(), options.ticket, options.is_host);
        app.info(format!(
            "* you are {}. type to chat, !help for commands, /quit to leave.",
            show(&link.me)
        ));
        match cleared {
            Some(0) => {}
            Some(bytes) => app.info(format!(
                "* deleted {} of tracks from past sessions",
                megabytes(bytes)
            )),
            None => app.info("* another crabwave is running: kept the downloaded tracks"),
        }
        if options.offset_ms != 0 {
            app.set_offset(options.offset_ms);
            app.show_offset();
        }
        if let Some(ms) = options.max_length_ms {
            link.tx
                .send(Message::MaxLength { ms })
                .await
                .context("disconnected from the room")?;
        }
        session(
            link,
            &cache,
            &mpv,
            &mut mpv_events,
            &mut app,
            &mut screen,
            user,
        )
        .await
    }
    .await;
    mpv.quit().await;
    result
}

async fn session(
    link: &mut Link,
    cache: &Cache,
    mpv: &Mpv,
    mpv_events: &mut mpsc::UnboundedReceiver<MpvEvent>,
    app: &mut App,
    screen: &mut Screen,
    mut user: mpsc::UnboundedReceiver<UserEvent>,
) -> Result<()> {
    let start = Instant::now();
    let now = || start.elapsed().as_millis() as i64;
    let mut peer = Peer::new(now());
    peer.set_output_latency(app.offset_ms);

    let (done_tx, mut done_rx) = mpsc::unbounded_channel();
    // The rest of a playlist a queued video came from, waiting for `!yes`.
    let mut offer: Option<Vec<TrackRef>> = None;
    // The running download (one at a time): aborting it kills yt-dlp's process tree.
    let mut download: Option<(TrackId, AbortHandle)> = None;
    let mut stall = Stall::default();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // In raw mode Ctrl-C arrives as a key instead; this covers `--plain`.
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        for id in queued_ids(peer.queue()) {
            app.set_download(id.clone(), peer.download_status(id));
        }
        screen.show(app)?;
        let effects = tokio::select! {
            _ = &mut ctrl_c => return Ok(()),
            event = user.recv() => {
                let mut effects_now: Vec<PeerEffect> = Vec::new();
                let line = match event {
                    None | Some(UserEvent::Line(None)) => return Ok(()),
                    Some(UserEvent::Line(Some(line))) => line,
                    Some(UserEvent::Key(key)) => match app.on_key(key) {
                        None => continue,
                        Some(Action::Quit) => return Ok(()),
                        Some(Action::Submit(line)) => line,
                    },
                    Some(UserEvent::Resize) => continue,
                };
                let request = match input::parse(&line) {
                    Input::Quit => return Ok(()),
                    Input::Empty => None,
                    Input::Chat(text) => Some(Message::Chat { from: link.me.clone(), text }),
                    Input::Add(query) => {
                        let playlist = link::youtube_playlist(query.trim());
                        let video = link::single_track(query.trim())
                            .and(playlist.as_ref())
                            .and_then(|_| video_id(query.trim()));
                        if playlist.is_some() {
                            let (cache, done) = (cache.clone(), done_tx.clone());
                            let max_ms = peer.queue().max_track_ms;
                            let (url, video) = (query.clone(), video.clone());
                            tokio::spawn(async move {
                                let result = cache.list_playlist(&url, max_ms).await;
                                let _ = done.send(Done::Listed { video, result });
                            });
                        }
                        if playlist.is_some() && video.is_none() {
                            app.info("* reading the playlist…");
                        } else if let Err(why) = crabwave_fetch::search_target(&query) {
                            // Refused links are reported at once; `resolve` checks again.
                            app.error(format!("* {why}. Or type search terms."));
                        } else {
                            app.info(format!("* searching for {query:?}…"));
                            let (cache, done) = (cache.clone(), done_tx.clone());
                            let max_ms = peer.queue().max_track_ms;
                            tokio::spawn(async move {
                                let result = cache.resolve(&query, max_ms).await;
                                let _ = done.send(Done::Resolved { query, result });
                            });
                        }
                        None
                    }
                    Input::Yes => {
                        match offer.take() {
                            Some(tracks) => {
                                app.info(format!("* queuing {} more tracks", tracks.len()));
                                effects_now.extend(peer.add_many(tracks, now()));
                            }
                            None => app.error("* nothing to say yes to"),
                        }
                        None
                    }
                    Input::No => {
                        if offer.take().is_some() {
                            app.info("* ok, just that one");
                        }
                        None
                    }
                    Input::Skip => Some(Message::Skip),
                    Input::Pause => Some(Message::Pause),
                    Input::Resume => Some(Message::Resume),
                    Input::Queue => {
                        app.show_queue();
                        None
                    }
                    Input::Ticket => {
                        app.show_ticket();
                        None
                    }
                    Input::ClearCache => {
                        let queued: Vec<TrackId> = queued_ids(peer.queue()).cloned().collect();
                        let freed = cache.clear(&queued);
                        app.info(format!(
                            "* deleted {} of downloaded tracks (the queue's are kept)",
                            megabytes(freed)
                        ));
                        None
                    }
                    Input::Kick(_) if !app.is_host => {
                        app.error("* only the host can kick");
                        None
                    }
                    Input::Kick(name) => Some(Message::Kick { peer: PeerId(name) }),
                    Input::MaxLength(None) => {
                        app.show_max_length();
                        None
                    }
                    Input::MaxLength(Some(_)) if !app.is_host => {
                        app.error("* only the host can change the track length limit");
                        None
                    }
                    Input::MaxLength(Some(ms)) => Some(Message::MaxLength { ms }),
                    Input::Volume(None) => {
                        app.show_volume();
                        None
                    }
                    Input::Volume(Some(percent)) => {
                        match mpv.set_volume(percent).await {
                            Ok(()) => {
                                app.set_volume(percent);
                                app.show_volume();
                            }
                            Err(e) => app.error(format!("* could not set the volume: {e:#}")),
                        }
                        None
                    }
                    Input::Offset(None) => {
                        app.show_offset();
                        None
                    }
                    Input::Offset(Some(ms)) => {
                        peer.set_output_latency(ms);
                        app.set_offset(peer.output_latency());
                        app.show_offset();
                        None
                    }
                    Input::Help => {
                        app.show_help(input::HELP);
                        None
                    }
                    Input::Invalid(why) => {
                        app.error(format!("* {why}"));
                        None
                    }
                };
                if let Some(msg) = request {
                    effects_now.extend(peer.request(msg, now()));
                }
                effects_now
            }
            msg = link.rx.recv() => match msg {
                None => bail!("disconnected from the room"),
                Some(Message::Roster { peers, host }) => {
                    app.set_host(host);
                    app.set_roster(peers);
                    vec![]
                }
                Some(Message::Notice { text }) => {
                    app.error(format!("* {}", sanitize_display(&text, MAX_CHAT_LEN)));
                    vec![]
                }
                Some(Message::Readiness { track, ready }) => {
                    app.set_readiness(track, ready);
                    vec![]
                }
                Some(msg) => {
                    let effects = peer.handle(msg, now());
                    if peer.queue() != &app.queue {
                        app.set_queue(peer.queue().clone());
                    }
                    effects
                }
            },
            Some(done) = done_rx.recv() => match done {
                Done::Resolved { result: Ok(track), .. } => {
                    peer.request(Message::Add { track }, now())
                }
                Done::Listed { video: None, result: Ok(playlist) } => {
                    if playlist.tracks.is_empty() {
                        app.error(format!(
                            "* nothing to queue in {:?}{}",
                            playlist.title,
                            skipped(playlist.skipped)
                        ));
                        vec![]
                    } else {
                        app.info(format!(
                            "* queuing {} tracks from {:?}{}",
                            playlist.tracks.len(),
                            playlist.title,
                            skipped(playlist.skipped)
                        ));
                        peer.add_many(playlist.tracks, now())
                    }
                }
                Done::Listed { video: Some(video), result: Ok(playlist) } => {
                    let rest = playlist.after(&video);
                    if !rest.is_empty() {
                        app.info(format!(
                            "* that video is from the playlist {:?}: !yes queues its next {} tracks too, !no doesn't",
                            playlist.title,
                            rest.len()
                        ));
                        offer = Some(rest);
                    }
                    vec![]
                }
                Done::Listed { video: None, result: Err(e) } => {
                    app.error(format!("* could not read the playlist: {e:#}"));
                    vec![]
                }
                // The video itself is queued anyway: no need to bother the user.
                Done::Listed { video: Some(_), result: Err(_) } => vec![],
                Done::Resolved { query, result: Err(e) } => {
                    app.error(format!("* could not find {query:?}: {e:#}"));
                    vec![]
                }
                Done::Downloaded { track, result: Ok(()) } => {
                    let effects = peer.download_finished(track.id, now());
                    let queued: Vec<TrackId> = queued_ids(peer.queue()).cloned().collect();
                    cache.evict(MAX_CACHE_BYTES, &queued);
                    effects
                }
                Done::Downloaded { track, result: Err(e) } => {
                    let effects = peer.download_failed(track.id.clone(), now());
                    let next = match peer.download_status(&track.id) {
                        DownloadStatus::Retrying { failures } => {
                            let secs = retry_delay(failures).unwrap_or(0) / 1000;
                            format!("retrying in {secs} s")
                        }
                        DownloadStatus::Failed => "giving up on it".into(),
                        _ => "no longer queued".into(),
                    };
                    app.error(format!(
                        "* could not download {} ({next}): {e:#}",
                        title(&track)
                    ));
                    effects
                }
            },
            _ = tick.tick() => match mpv.position_ms().await {
                Ok(position) => {
                    stall.recovered(app);
                    // The room's clock, not mpv's report: that one jumps back and forth
                    // around every drift correction.
                    app.set_position(peer.room_position(now()));
                    app.set_connections(link.connections());
                    peer.tick(now(), position)
                }
                // Busy, not gone: skip this tick and ask again on the next one. Steering
                // resumes (and corrects any drift) once mpv answers.
                Err(e) if crabwave_mpv::is_timeout(&e) => {
                    stall.stalled(app);
                    vec![]
                }
                Err(e) => return Err(e),
            },
            event = mpv_events.recv() => match event {
                None => bail!("mpv exited"),
                Some(MpvEvent::EndFile { reason }) if reason == "error" => {
                    app.error("* mpv could not play the track");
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
                // `Peer` asks for one download at a time.
                PeerEffect::Download(track) => {
                    let (cache, done) = (cache.clone(), done_tx.clone());
                    let id = track.id.clone();
                    let task = tokio::spawn(async move {
                        let result = cache.download(&track).await.map(drop);
                        let _ = done.send(Done::Downloaded { track, result });
                    });
                    download = Some((id, task.abort_handle()));
                }
                PeerEffect::CancelDownload(id) => {
                    if let Some((_, task)) = download.take_if(|(running, _)| *running == id) {
                        task.abort();
                    }
                }
                PeerEffect::Player(cmd) => {
                    match mpv.apply(cmd, |id: &TrackId| cache.find(id)).await {
                        Ok(()) => {}
                        // Sent: mpv runs it once it catches up.
                        Err(e) if crabwave_mpv::is_timeout(&e) => stall.stalled(app),
                        Err(e) => app.error(format!("* player: {e:#}")),
                    }
                }
                PeerEffect::Chat { from, text } => app.chat(&from, &text),
                PeerEffect::Warning(text) => app.error(format!("* {text}")),
                PeerEffect::QueueFull { dropped } => app.error(format!(
                    "* the queue is full: {dropped} tracks from the playlist were left out"
                )),
            }
        }
    }
}

/// The video a YouTube link names, as a track id.
fn video_id(url: &str) -> Option<TrackId> {
    let plain = link::single_track(url)?;
    let id = plain.strip_prefix("https://www.youtube.com/watch?v=")?;
    Some(TrackId(format!("youtube:{id}")))
}

/// ` (3 skipped: unavailable, live or too long)`, or nothing.
fn skipped(count: usize) -> String {
    match count {
        0 => String::new(),
        n => format!(" ({n} skipped: unavailable, live or too long)"),
    }
}

/// Whether mpv has stopped answering in time, so a stall is reported once, not per command.
#[derive(Default)]
struct Stall(bool);

impl Stall {
    fn stalled(&mut self, app: &mut App) {
        if !std::mem::replace(&mut self.0, true) {
            app.error("* mpv is not responding (audio device waking up?), waiting for it");
        }
    }

    fn recovered(&mut self, app: &mut App) {
        if std::mem::take(&mut self.0) {
            app.error("* mpv is responding again");
        }
    }
}

/// `12.3 MB`.
fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

/// The current track's id, then the upcoming ones.
fn queued_ids(queue: &QueueState) -> impl Iterator<Item = &TrackId> {
    queue
        .now_playing
        .iter()
        .map(|np| &np.item)
        .chain(&queue.upcoming)
        .map(|item| &item.track.id)
}

/// Where the [`App`] is shown.
enum Screen {
    /// Prints each new log line once.
    Plain {
        printed: usize,
    },
    Tui(Tui),
}

impl Screen {
    fn start(plain: bool) -> Result<(Self, mpsc::UnboundedReceiver<UserEvent>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        if plain {
            tokio::spawn(async move {
                let mut stdin = BufReader::new(tokio::io::stdin()).lines();
                loop {
                    let line = stdin.next_line().await.unwrap_or(None);
                    let end = line.is_none();
                    if tx.send(UserEvent::Line(line)).is_err() || end {
                        break;
                    }
                }
            });
            return Ok((Screen::Plain { printed: 0 }, rx));
        }
        let terminal = ratatui::try_init().context("could not start the terminal UI")?;
        let screen = Screen::Tui(Tui(terminal));
        // crossterm's reader blocks, so it gets a thread. It stops once the room loop is
        // gone (checked between polls).
        thread::spawn(move || {
            while !tx.is_closed() {
                match event::poll(Duration::from_millis(100)) {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(_) => break,
                }
                let sent = match event::read() {
                    Ok(Event::Key(key)) => tx.send(UserEvent::Key(key)),
                    Ok(Event::Resize(..)) => tx.send(UserEvent::Resize),
                    Ok(_) => Ok(()),
                    Err(_) => break,
                };
                if sent.is_err() {
                    break;
                }
            }
        });
        Ok((screen, rx))
    }

    fn show(&mut self, app: &App) -> Result<()> {
        match self {
            Screen::Plain { printed } => {
                let (lines, total) = app.log_since(*printed);
                let mut out = std::io::stdout().lock();
                for line in lines {
                    writeln!(out, "{}", line.plain())?;
                }
                *printed = total;
            }
            Screen::Tui(tui) => {
                tui.0
                    .draw(|f| ui::render(app, f))
                    .map_err(|e| anyhow!("drawing the terminal UI: {e}"))?;
            }
        }
        Ok(())
    }
}

/// The TUI terminal; restores the normal screen when dropped.
struct Tui(DefaultTerminal);

impl Drop for Tui {
    fn drop(&mut self) {
        ratatui::restore();
    }
}
