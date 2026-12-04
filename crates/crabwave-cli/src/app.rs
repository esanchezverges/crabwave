//! What a room's screen shows, as plain state updated from events: messages from the room,
//! keys, the track's position, downloads, connection snapshots. No I/O here: `room` feeds it,
//! `ui::render` draws it (TUI) or `room` prints its log (`--plain`).

use std::collections::{HashMap, VecDeque};

use crabwave_core::leader::MAX_CHAT_LEN;
use crabwave_core::protocol::{
    MAX_TITLE_CHARS, PeerId, QueueItem, QueueState, TrackId, TrackRef, format_length,
    sanitize_display,
};
use crabwave_net::{ConnStatus, Remote};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::{clock, show};

/// Log lines kept for the chat pane. Older ones scroll away for good.
pub const MAX_LOG: usize = 500;
/// Longest line the input box accepts (the leader truncates chat to this anyway).
pub const MAX_INPUT_CHARS: usize = MAX_CHAT_LEN;
/// Longest log line kept (yt-dlp errors can be long).
const MAX_LOG_LINE_CHARS: usize = 2_000;
/// Lines moved by PageUp / PageDown in the chat pane.
const SCROLL_STEP: usize = 5;

/// This peer's copy of a queued track, as `Peer` reports it.
pub use crabwave_core::peer::DownloadStatus as Download;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogLine {
    /// Already sanitized for the terminal.
    Chat {
        from: String,
        text: String,
    },
    /// Room events: joins, leaves, track changes, command output.
    Info(String),
    Error(String),
}

impl LogLine {
    /// The line as `--plain` mode prints it.
    pub fn plain(&self) -> String {
        match self {
            LogLine::Chat { from, text } => format!("[{from}] {text}"),
            LogLine::Info(s) | LogLine::Error(s) => s.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Room,
    /// The ticket alone on screen, so it can be selected and copied.
    Ticket,
}

/// What a key asked the room loop to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// A line typed and sent with Enter; `input::parse` decides what it means.
    Submit(String),
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    /// The track is current but has no anchor yet: waiting for everyone's download.
    Waiting,
    Paused,
    Playing,
}

/// The now-playing pane's contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playing<'a> {
    pub item: &'a QueueItem,
    pub state: PlayState,
    /// Where the track is in the room, clamped to the track's length. `None` until the
    /// clock is synced.
    pub position_ms: Option<i64>,
    pub download: Option<Download>,
}

/// One roster entry, with its connection if this peer has one to it (the host does).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    pub you: bool,
    /// Hosts the room.
    pub host: bool,
    /// Has the current track downloaded. `None` when nothing is current.
    pub ready: Option<bool>,
    pub link: Option<ConnStatus>,
}

#[derive(Debug)]
pub struct App {
    pub me: PeerId,
    pub ticket: String,
    pub is_host: bool,
    pub queue: QueueState,
    pub roster: Vec<PeerId>,
    /// Who hosts the room, from the roster.
    pub host: Option<PeerId>,
    /// Who has which track, from the leader: (track, ready peers).
    pub readiness: Option<(Option<TrackId>, Vec<PeerId>)>,
    pub conns: Vec<ConnStatus>,
    /// Where the track is in the room (`Peer::room_position`), not mpv's report.
    pub position_ms: Option<i64>,
    pub downloads: HashMap<TrackId, Download>,
    /// Output latency compensation: how far ahead of the room this peer plays.
    pub offset_ms: i64,
    /// Your own player's volume, 0 to 100 (`/volume`).
    pub volume: u8,
    pub view: View,
    /// Chat pane lines scrolled up from the bottom (0 = following new lines).
    pub scroll: usize,
    log: VecDeque<LogLine>,
    /// Lines ever logged, including those dropped from `log`.
    logged: usize,
    input: String,
    /// Cursor position in `input`, in chars.
    cursor: usize,
    history: Vec<String>,
    /// Index into `history` while browsing it with Up/Down.
    browsing: Option<usize>,
}

impl App {
    pub fn new(me: PeerId, ticket: String, is_host: bool) -> Self {
        let host = is_host.then(|| me.clone());
        Self {
            me,
            ticket,
            is_host,
            queue: QueueState::default(),
            roster: Vec::new(),
            host,
            readiness: None,
            conns: Vec::new(),
            position_ms: None,
            downloads: HashMap::new(),
            offset_ms: 0,
            volume: 100,
            view: View::Room,
            scroll: 0,
            log: VecDeque::new(),
            logged: 0,
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            browsing: None,
        }
    }

    // ---- events from the room ----

    pub fn set_queue(&mut self, queue: QueueState) {
        for line in queue_changes(&self.queue, &queue) {
            self.info(line);
        }
        self.queue = queue;
    }

    pub fn set_roster(&mut self, peers: Vec<PeerId>) {
        if self.roster.is_empty() {
            let names: Vec<String> = peers.iter().map(show).collect();
            self.info(format!("* in the room: {}", names.join(", ")));
        } else {
            let joined: Vec<_> = peers.iter().filter(|p| !self.roster.contains(p)).collect();
            let left: Vec<_> = self.roster.iter().filter(|p| !peers.contains(p)).collect();
            let lines: Vec<String> = joined
                .into_iter()
                .map(|p| format!("* {} joined", show(p)))
                .chain(left.into_iter().map(|p| format!("* {} left", show(p))))
                .collect();
            for line in lines {
                self.info(line);
            }
        }
        self.roster = peers;
    }

    pub fn set_host(&mut self, host: PeerId) {
        self.host = Some(host);
    }

    pub fn set_readiness(&mut self, track: Option<TrackId>, ready: Vec<PeerId>) {
        self.readiness = Some((track, ready));
    }

    /// Who has the current track, if the leader said so for that track.
    pub fn ready_for_current(&self) -> Option<&[PeerId]> {
        let current = &self.queue.now_playing.as_ref()?.item.track.id;
        match &self.readiness {
            Some((Some(track), ready)) if track == current => Some(ready),
            _ => None,
        }
    }

    pub fn chat(&mut self, from: &PeerId, text: &str) {
        self.push(LogLine::Chat {
            from: show(from),
            text: sanitize_display(text, MAX_CHAT_LEN),
        });
    }

    pub fn info(&mut self, line: impl Into<String>) {
        self.push(LogLine::Info(line.into()));
    }

    pub fn error(&mut self, line: impl Into<String>) {
        self.push(LogLine::Error(line.into()));
    }

    pub fn set_position(&mut self, position_ms: Option<i64>) {
        self.position_ms = position_ms;
    }

    pub fn set_connections(&mut self, conns: Vec<ConnStatus>) {
        self.conns = conns;
    }

    pub fn set_download(&mut self, track: TrackId, state: Download) {
        self.downloads.insert(track, state);
    }

    pub fn set_offset(&mut self, ms: i64) {
        self.offset_ms = ms;
    }

    /// `/maxlength` without a value.
    pub fn show_max_length(&mut self) {
        let mut line = format!(
            "* tracks in this room can be at most {}",
            format_length(self.queue.max_track_ms)
        );
        if self.is_host {
            line.push_str(". /maxlength <length> to change it, like 3h or 90m");
        }
        self.info(line);
    }

    pub fn set_volume(&mut self, percent: u8) {
        self.volume = percent.min(100);
    }

    /// `/volume`, alone or after a change.
    pub fn show_volume(&mut self) {
        self.info(format!(
            "* volume: {}% (only yours). /volume <0-100> to change it",
            self.volume
        ));
    }

    /// `/offset` without a value.
    pub fn show_offset(&mut self) {
        let line = if self.offset_ms == 0 {
            "* offset: 0 ms (no output latency compensation). /offset <ms> to play ahead".into()
        } else {
            format!(
                "* offset: you play {} ms ahead to make up for slow audio output. /offset 0 to turn off",
                self.offset_ms
            )
        };
        self.info(line);
    }

    pub fn show_ticket(&mut self) {
        self.view = View::Ticket;
        self.info(format!("* ticket: {}", self.ticket));
    }

    pub fn show_help(&mut self, help: &str) {
        for line in help.lines() {
            self.info(line.to_owned());
        }
    }

    pub fn show_queue(&mut self) {
        let mut lines = Vec::new();
        match &self.queue.now_playing {
            None => lines.push("* nothing playing. !add <url or search terms> to start".into()),
            Some(np) => {
                let state = match np.anchor {
                    None => "waiting for downloads",
                    Some(a) if a.paused => "paused",
                    Some(_) => "playing",
                };
                lines.push(format!("♪ {} ({state})", describe(&np.item)));
            }
        }
        for (i, item) in self.queue.upcoming.iter().enumerate() {
            lines.push(format!("  {}. {}", i + 1, describe(item)));
        }
        for line in lines {
            self.info(line);
        }
    }

    /// Every line is made safe here, whatever its source (chat, titles, yt-dlp's stderr in
    /// errors): `--plain` prints it as is.
    fn push(&mut self, line: LogLine) {
        let line = match line {
            LogLine::Chat { from, text } => LogLine::Chat {
                from: safe_line(&from),
                text: safe_line(&text),
            },
            LogLine::Info(s) => LogLine::Info(safe_line(&s)),
            LogLine::Error(s) => LogLine::Error(safe_line(&s)),
        };
        if self.log.len() == MAX_LOG {
            self.log.pop_front();
        }
        self.log.push_back(line);
        self.logged += 1;
        if self.scroll > 0 {
            self.scroll += 1; // keep the lines being read in place
        }
    }

    // ---- keys ----

    pub fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        // Windows reports releases too; acting on them would type every char twice.
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return Some(Action::Quit);
        }
        if self.view == View::Ticket {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                self.view = View::Room;
            }
            return None;
        }
        match key.code {
            KeyCode::Enter => {
                let line = std::mem::take(&mut self.input);
                self.cursor = 0;
                self.browsing = None;
                if line.trim().is_empty() {
                    return None;
                }
                if self.history.last() != Some(&line) {
                    self.history.push(line.clone());
                }
                self.scroll = 0;
                return Some(Action::Submit(line));
            }
            KeyCode::Char('u') if ctrl => self.set_input(String::new()),
            KeyCode::Char(c) if !ctrl => {
                if self.input.chars().count() < MAX_INPUT_CHARS {
                    let at = self.byte_at(self.cursor);
                    self.input.insert(at, c);
                    self.cursor += 1;
                }
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                let at = self.byte_at(self.cursor);
                self.input.remove(at);
            }
            KeyCode::Delete if self.cursor < self.input.chars().count() => {
                let at = self.byte_at(self.cursor);
                self.input.remove(at);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.chars().count(),
            KeyCode::Esc => self.set_input(String::new()),
            KeyCode::Up if !self.history.is_empty() => {
                let i = match self.browsing {
                    None => self.history.len() - 1,
                    Some(i) => i.saturating_sub(1),
                };
                self.browsing = Some(i);
                self.set_input(self.history[i].clone());
            }
            KeyCode::Down => match self.browsing {
                Some(i) if i + 1 < self.history.len() => {
                    self.browsing = Some(i + 1);
                    self.set_input(self.history[i + 1].clone());
                }
                Some(_) => {
                    self.browsing = None;
                    self.set_input(String::new());
                }
                None => {}
            },
            KeyCode::PageUp => {
                self.scroll = (self.scroll + SCROLL_STEP).min(self.log.len());
            }
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(SCROLL_STEP),
            _ => {}
        }
        None
    }

    fn set_input(&mut self, text: String) {
        self.cursor = text.chars().count();
        self.input = text;
    }

    fn byte_at(&self, chars: usize) -> usize {
        self.input
            .char_indices()
            .nth(chars)
            .map_or(self.input.len(), |(i, _)| i)
    }

    // ---- views for rendering ----

    pub fn input(&self) -> &str {
        &self.input
    }

    /// Cursor position in the input line, in chars.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn log(&self) -> impl ExactSizeIterator<Item = &LogLine> {
        self.log.iter()
    }

    /// Lines logged after the first `printed` ever logged, and the new total. Lines that
    /// already scrolled out of the log are skipped.
    pub fn log_since(&self, printed: usize) -> (impl Iterator<Item = &LogLine>, usize) {
        let new = self.logged.saturating_sub(printed).min(self.log.len());
        (self.log.iter().skip(self.log.len() - new), self.logged)
    }

    pub fn playing(&self) -> Option<Playing<'_>> {
        let np = self.queue.now_playing.as_ref()?;
        let state = match np.anchor {
            None => PlayState::Waiting,
            Some(a) if a.paused => PlayState::Paused,
            Some(_) => PlayState::Playing,
        };
        let duration = np.item.track.duration_ms;
        let position_ms = match state {
            PlayState::Waiting => None,
            _ => self
                .position_ms
                .map(|p| duration.map_or(p, |d| p.min(d)).max(0)),
        };
        Some(Playing {
            item: &np.item,
            state,
            position_ms,
            download: self.downloads.get(&np.item.track.id).copied(),
        })
    }

    pub fn upcoming(&self) -> impl Iterator<Item = (&QueueItem, Option<Download>)> {
        self.queue
            .upcoming
            .iter()
            .map(|item| (item, self.downloads.get(&item.track.id).copied()))
    }

    /// The roster, with each peer's connection where this peer has one (host only). Just
    /// us until the first roster arrives (the host gets one when someone joins).
    pub fn people(&self) -> Vec<Person> {
        let me = [self.me.clone()];
        let roster = if self.roster.is_empty() {
            &me[..]
        } else {
            &self.roster
        };
        let current = self.queue.now_playing.is_some();
        let ready = self.ready_for_current().unwrap_or(&[]);
        roster
            .iter()
            .map(|id| Person {
                name: show(id),
                you: *id == self.me,
                host: self.host.as_ref() == Some(id),
                ready: current.then(|| ready.contains(id)),
                link: self
                    .conns
                    .iter()
                    .find(|c| c.peer == Remote::Peer(id.clone()))
                    .cloned(),
            })
            .collect()
    }

    /// A joiner's connection to the host.
    pub fn host_link(&self) -> Option<&ConnStatus> {
        self.conns.iter().find(|c| c.peer == Remote::Host)
    }
}

/// One terminal-safe line: line breaks and tabs become spaces, other control and invisible
/// characters go (see [`sanitize_display`]), and it is cut to [`MAX_LOG_LINE_CHARS`].
fn safe_line(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    sanitize_display(&flat, MAX_LOG_LINE_CHARS)
}

/// Lines announcing what changed between two queue states (new tracks, track changes,
/// pause/resume). Empty if nothing visible changed.
pub fn queue_changes(before: &QueueState, after: &QueueState) -> Vec<String> {
    let mut out = Vec::new();

    if before.max_track_ms != after.max_track_ms {
        out.push(format!(
            "* tracks in this room can now be at most {}",
            format_length(after.max_track_ms)
        ));
    }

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

pub fn describe(item: &QueueItem) -> String {
    format!(
        "{} · added by {}",
        describe_track(&item.track),
        show(&item.added_by)
    )
}

pub fn describe_track(track: &TrackRef) -> String {
    format!("{} [{}]", title(track), length(track))
}

pub fn length(track: &TrackRef) -> String {
    track.duration_ms.map_or_else(|| "live".into(), clock)
}

pub fn title(track: &TrackRef) -> String {
    sanitize_display(&track.title, MAX_TITLE_CHARS)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use super::*;
    use crabwave_core::protocol::{Anchor, NowPlaying};
    use crabwave_net::Path as NetPath;

    pub fn item(id: &str) -> QueueItem {
        QueueItem {
            track: TrackRef {
                id: TrackId(id.into()),
                url: format!("https://www.youtube.com/watch?v={id}"),
                title: id.into(),
                duration_ms: Some(61_000),
            },
            added_by: PeerId("ana".into()),
        }
    }

    pub fn state(now: Option<(&str, Option<bool>)>, upcoming: &[&str]) -> QueueState {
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
            ..QueueState::default()
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            assert_eq!(app.on_key(key(KeyCode::Char(c))), None);
        }
    }

    fn app() -> App {
        App::new(PeerId("eric".into()), "cw1ticket".into(), true)
    }

    fn plain_log(app: &App) -> Vec<String> {
        app.log().map(LogLine::plain).collect()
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

    #[test]
    fn roster_changes_are_logged() {
        let mut app = app();
        app.set_roster(vec![PeerId("ana".into()), PeerId("eric".into())]);
        app.set_roster(vec![PeerId("bob".into()), PeerId("eric".into())]);
        assert_eq!(
            plain_log(&app),
            ["* in the room: ana, eric", "* bob joined", "* ana left"]
        );
    }

    #[test]
    fn queue_updates_log_and_drive_now_playing() {
        let mut app = app();
        assert_eq!(app.playing(), None);

        app.set_queue(state(Some(("a", None)), &["b"]));
        app.set_download(TrackId("a".into()), Download::Downloading);
        app.set_position(Some(5_000)); // stale: nothing has started
        let p = app.playing().unwrap();
        assert_eq!(p.state, PlayState::Waiting);
        assert_eq!(p.position_ms, None);
        assert_eq!(p.download, Some(Download::Downloading));

        app.set_queue(state(Some(("a", Some(false))), &["b"]));
        app.set_position(Some(70_000)); // past the end: clamped to the duration
        let p = app.playing().unwrap();
        assert_eq!(p.state, PlayState::Playing);
        assert_eq!(p.position_ms, Some(61_000));

        app.set_queue(state(Some(("a", Some(true))), &["b"]));
        assert_eq!(app.playing().unwrap().state, PlayState::Paused);
        let upcoming: Vec<_> = app
            .upcoming()
            .map(|(i, d)| (i.track.title.clone(), d))
            .collect();
        assert_eq!(upcoming, [("b".to_string(), None)]);

        assert_eq!(
            plain_log(&app),
            [
                "+ b [1:01] queued by ana",
                "♪ now playing: a [1:01] · added by ana",
                "⏸ paused"
            ]
        );
    }

    #[test]
    fn chat_is_sanitized() {
        let mut app = app();
        app.chat(&PeerId("ana\u{1b}[2J".into()), "hi\u{202e} there\u{7}");
        assert_eq!(plain_log(&app), ["[ana[2J] hi there"]);
    }

    #[test]
    fn every_log_line_is_terminal_safe() {
        let mut app = app();
        // E.g. a title or yt-dlp's stderr inside an error.
        app.error("* could not download: ERROR: \u{1b}]0;pwned\u{7}bad\n\u{1b}[2Jline2\u{202e}");
        app.info("* x\u{1b}[31m\ty");
        app.chat(&PeerId("ana".into()), "a\nb");
        assert_eq!(
            plain_log(&app),
            [
                "* could not download: ERROR: ]0;pwnedbad [2Jline2",
                "* x[31m y",
                "[ana] ab"
            ]
        );
        app.info("x".repeat(10_000));
        assert_eq!(app.log().last().unwrap().plain().len(), MAX_LOG_LINE_CHARS);
    }

    #[test]
    fn log_is_bounded_and_plain_mode_sees_each_line_once() {
        let mut app = app();
        app.info("one");
        let (lines, printed) = app.log_since(0);
        assert_eq!(lines.count(), 1);
        for i in 0..MAX_LOG + 10 {
            app.info(format!("line {i}"));
        }
        assert_eq!(app.log().len(), MAX_LOG);
        let (lines, total) = app.log_since(printed);
        let lines: Vec<_> = lines.map(LogLine::plain).collect();
        assert_eq!(lines.len(), MAX_LOG); // the 10 oldest new ones scrolled away
        assert_eq!(lines.last().unwrap(), &format!("line {}", MAX_LOG + 9));
        assert_eq!(total, MAX_LOG + 11);
        assert_eq!(app.log_since(total).0.count(), 0);
    }

    #[test]
    fn typing_editing_and_submitting() {
        let mut app = app();
        type_str(&mut app, "helo");
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Char('l')));
        assert_eq!((app.input(), app.cursor()), ("hello", 4));
        app.on_key(key(KeyCode::End));
        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::Home));
        app.on_key(key(KeyCode::Delete));
        assert_eq!(app.input(), "ell");
        type_str(&mut app, "é");
        assert_eq!(app.input(), "éell");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Submit("éell".into()))
        );
        assert_eq!((app.input(), app.cursor()), ("", 0));
        // Enter on an empty line does nothing.
        assert_eq!(app.on_key(key(KeyCode::Enter)), None);
    }

    #[test]
    fn key_releases_are_ignored() {
        let mut app = app();
        let mut release = key(KeyCode::Char('x'));
        release.kind = KeyEventKind::Release;
        app.on_key(key(KeyCode::Char('x')));
        app.on_key(release);
        assert_eq!(app.input(), "x");
    }

    #[test]
    fn history_with_up_and_down() {
        let mut app = app();
        for line in ["!add a", "hi"] {
            type_str(&mut app, line);
            app.on_key(key(KeyCode::Enter));
        }
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input(), "hi");
        app.on_key(key(KeyCode::Up));
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input(), "!add a");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input(), "hi");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input(), "");
    }

    #[test]
    fn ctrl_c_quits_and_ctrl_u_clears() {
        let mut app = app();
        type_str(&mut app, "abc");
        assert_eq!(app.on_key(ctrl('u')), None);
        assert_eq!(app.input(), "");
        assert_eq!(app.on_key(ctrl('c')), Some(Action::Quit));
        app.show_ticket();
        assert_eq!(app.on_key(ctrl('c')), Some(Action::Quit));
    }

    #[test]
    fn ticket_view_closes_without_typing() {
        let mut app = app();
        app.show_ticket();
        assert_eq!(app.view, View::Ticket);
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(app.input(), "");
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.view, View::Room);
        assert_eq!(plain_log(&app), ["* ticket: cw1ticket"]);
    }

    #[test]
    fn scrolling_holds_position_as_lines_arrive() {
        let mut app = app();
        for i in 0..20 {
            app.info(format!("{i}"));
        }
        app.on_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll, 5);
        app.info("new");
        assert_eq!(app.scroll, 6);
        app.on_key(key(KeyCode::PageDown));
        app.on_key(key(KeyCode::PageDown));
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn people_get_their_connections() {
        let mut app = app();
        app.set_roster(vec![PeerId("ana".into()), PeerId("eric".into())]);
        let ana = ConnStatus {
            peer: Remote::Peer(PeerId("ana".into())),
            path: NetPath::Relay,
            rtt: Some(Duration::from_millis(80)),
        };
        app.set_connections(vec![ana.clone()]);
        let people = app.people();
        assert_eq!(people[0].link, Some(ana));
        assert!(!people[0].you);
        assert_eq!(people[1].link, None);
        assert!(people[1].you);
        assert_eq!(app.host_link(), None);
    }

    #[test]
    fn offset_is_shown_on_request() {
        let mut app = app();
        app.show_offset();
        app.set_offset(200);
        app.show_offset();
        let log = plain_log(&app);
        assert!(log[0].starts_with("* offset: 0 ms"), "{log:?}");
        assert!(log[1].contains("200 ms ahead"), "{log:?}");
    }

    #[test]
    fn people_shows_us_before_the_first_roster() {
        let people = app().people();
        assert_eq!(people.len(), 1);
        assert!(people[0].you);
    }
}
