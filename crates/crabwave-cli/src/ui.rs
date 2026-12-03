//! Draws an [`App`]. Layout and styling only: what to show is decided in `app`.
//!
//! ```text
//! ┌ crabwave · you are eric · hosting ─────────────────────────────┐
//! │ ▶ Title [3:12] · added by ana                                  │
//! │ 1:02 / 3:12 ━━━━━━━━━━━━━━━━━━────────────────────────────────  │
//! └────────────────────────────────────────────────────────────────┘
//! ┌ Chat ──────────────────────────┐┌ Queue ───────────────────────┐
//! │ [ana] hi                       ││ 1. ✓ Next [2:00] · bob       │
//! │ * bob joined                   │└──────────────────────────────┘
//! │                                │┌ People ──────────────────────┐
//! │                                ││ ana     Direct · 3 ms        │
//! │                                ││ eric    (you) · offset +200  │
//! └────────────────────────────────┘└──────────────────────────────┘
//! ┌ > ─────────────────────────────────────────────────────────────┐
//! └────────────────────────────────────────────────────────────────┘
//!  !add <query> · !skip · !pause · !resume · /ticket · /quit ...
//! ```

use std::time::Duration;

use crabwave_core::protocol::format_length;
use crabwave_net::{ConnStatus, Path as NetPath};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, LineGauge, Paragraph, Wrap};

use crate::app::{App, Download, LogLine, PlayState, View, describe_track, length};
use crate::{clock, show};

pub const HINT: &str = "!add <url or search> · !skip · !pause · !resume · !queue · /ticket · !help · /quit · PgUp/PgDn scroll";

pub fn render(app: &App, f: &mut Frame) {
    if app.view == View::Ticket {
        render_ticket(app, f);
        return;
    }
    let [header, middle, input, hint] = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(4),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let [chat, side] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(middle);
    let people_rows = app.people().len() as u16 + 2 + u16::from(!app.is_host);
    let [queue, people] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(people_rows)]).areas(side);

    render_now_playing(app, f, header);
    render_chat(app, f, chat);
    render_queue(app, f, queue);
    render_people(app, f, people);
    render_input(app, f, input);
    f.render_widget(Paragraph::new(HINT).dim(), hint);
}

fn render_now_playing(app: &App, f: &mut Frame, area: Rect) {
    let role = if app.is_host { " · hosting" } else { "" };
    let block = Block::bordered().title(format!(
        " crabwave · you are {}{role}{}{} ",
        show(&app.me),
        offset_text(app.offset_ms),
        volume_text(app.volume)
    ));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [top, bottom] = Layout::vertical([Constraint::Length(1); 2]).areas(inner);

    let Some(playing) = app.playing() else {
        f.render_widget(
            Paragraph::new("nothing playing · !add <url or search terms> to start").dim(),
            top,
        );
        return;
    };
    let (icon, state_style) = match playing.state {
        PlayState::Playing => ("▶", Style::new().green()),
        PlayState::Paused => ("⏸", Style::new().yellow()),
        PlayState::Waiting => ("…", Style::new().dim()),
    };
    let track = &playing.item.track;
    f.render_widget(
        Line::from(vec![
            Span::styled(format!("{icon} "), state_style),
            Span::styled(describe_track(track), Style::new().bold()),
            Span::raw(format!(" · added by {}", show(&playing.item.added_by))).dim(),
        ]),
        top,
    );

    if playing.state == PlayState::Waiting {
        let mine = match playing.download {
            Some(Download::Ready) => "you're ready".to_string(),
            Some(Download::Failed) => "your download failed".into(),
            Some(Download::Retrying { failures }) => {
                format!("your download failed {failures}×, retrying")
            }
            Some(Download::Downloading) => "you're downloading".into(),
            Some(Download::Queued) | None => "your download is queued".into(),
        };
        let people = app.people();
        let ready = people.iter().filter(|p| p.ready == Some(true)).count();
        f.render_widget(
            Paragraph::new(format!(
                "waiting for everyone's download: {ready}/{} ready ({mine})",
                people.len()
            ))
            .dim(),
            bottom,
        );
        return;
    }
    let position = playing.position_ms.unwrap_or(0);
    let label = format!("{} / {}", clock(position), length(track));
    let ratio = track
        .duration_ms
        .filter(|d| *d > 0)
        .map_or(0.0, |d| position as f64 / d as f64)
        .clamp(0.0, 1.0);
    let label = if playing.state == PlayState::Paused {
        format!("{label} (paused)")
    } else {
        label
    };
    f.render_widget(
        LineGauge::default()
            .ratio(ratio)
            .label(label)
            .filled_symbol("━")
            .filled_style(state_style)
            .unfilled_style(Style::new().dark_gray()),
        bottom,
    );
}

fn render_chat(app: &App, f: &mut Frame, area: Rect) {
    let lines: Vec<Line> = app.log().map(log_line).collect();
    let block = Block::bordered().title(if app.scroll > 0 {
        format!(" Chat (↑{}, PgDn to follow) ", app.scroll)
    } else {
        " Chat ".into()
    });
    let inner_height = block.inner(area).height as usize;
    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(block);
    // Bottom-aligned: scroll so the newest lines (minus what the user scrolled up) show.
    let total = paragraph.line_count(area.width).saturating_sub(2);
    let top = total
        .saturating_sub(inner_height)
        .saturating_sub(app.scroll)
        .min(u16::MAX as usize) as u16;
    f.render_widget(paragraph.scroll((top, 0)), area);
}

fn log_line(line: &LogLine) -> Line<'_> {
    match line {
        LogLine::Chat { from, text } => Line::from(vec![
            Span::styled(from.as_str(), Style::new().bold().fg(name_color(from))),
            Span::raw(": "),
            Span::raw(text.as_str()),
        ]),
        LogLine::Info(s) => Line::styled(s.as_str(), Style::new().cyan()),
        LogLine::Error(s) => Line::styled(s.as_str(), Style::new().red()),
    }
}

/// A stable color per name, so speakers are easy to tell apart.
fn name_color(name: &str) -> Color {
    const COLORS: [Color; 6] = [
        Color::LightGreen,
        Color::LightYellow,
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
        Color::LightRed,
    ];
    let hash = name
        .bytes()
        .fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize));
    COLORS[hash % COLORS.len()]
}

fn render_queue(app: &App, f: &mut Frame, area: Rect) {
    let lines: Vec<Line> = app
        .upcoming()
        .enumerate()
        .map(|(i, (item, download))| {
            let (mark, style) = match download {
                Some(Download::Ready) => ("✓", Style::new().green()),
                Some(Download::Downloading) => ("↓", Style::new().yellow()),
                Some(Download::Retrying { .. }) => ("↻", Style::new().yellow()),
                Some(Download::Failed) => ("✗", Style::new().red()),
                Some(Download::Queued) | None => ("·", Style::new().dim()),
            };
            let mut spans = vec![
                Span::raw(format!("{}. ", i + 1)),
                Span::styled(format!("{mark} "), style),
                Span::raw(describe_track(&item.track)),
                Span::raw(format!(" · {}", show(&item.added_by))).dim(),
            ];
            match download {
                Some(Download::Retrying { failures }) => spans.push(Span::styled(
                    format!(" · failed {failures}×, retrying"),
                    style,
                )),
                Some(Download::Failed) => {
                    spans.push(Span::styled(" · download failed", style));
                }
                _ => {}
            }
            Line::from(spans)
        })
        .collect();
    let title = format!(
        " Queue ({}) · max {} ",
        app.queue.upcoming.len(),
        format_length(app.queue.max_track_ms)
    );
    let paragraph = if lines.is_empty() {
        Paragraph::new("empty").dim()
    } else {
        Paragraph::new(lines).wrap(Wrap { trim: false })
    };
    f.render_widget(paragraph.block(Block::bordered().title(title)), area);
}

fn render_people(app: &App, f: &mut Frame, area: Rect) {
    let mut lines = Vec::new();
    if !app.is_host {
        let label = match &app.host {
            Some(host) => format!("link to host {}: ", show(host)),
            None => "host link: ".into(),
        };
        let mut spans = vec![Span::raw(label).dim()];
        spans.extend(conn_spans(app.host_link()));
        lines.push(Line::from(spans));
    }
    for person in app.people() {
        // ✓ has the current track downloaded, · doesn't yet; nothing when nothing plays.
        let mark = match person.ready {
            Some(true) => Span::styled("✓ ", Style::new().green()),
            Some(false) => Span::raw("· ").dim(),
            None => Span::raw("  "),
        };
        let mut spans = vec![
            mark,
            Span::styled(
                format!("{:<12} ", person.name),
                Style::new().bold().fg(name_color(&person.name)),
            ),
        ];
        let tags: Vec<&str> = [(person.you, "you"), (person.host, "host")]
            .into_iter()
            .filter_map(|(on, tag)| on.then_some(tag))
            .collect();
        if !tags.is_empty() {
            let offset = if person.you {
                offset_text(app.offset_ms)
            } else {
                String::new()
            };
            spans.push(Span::raw(format!("({}){offset} ", tags.join(", "))).dim());
        }
        if !person.you && app.is_host {
            spans.extend(conn_spans(person.link.as_ref()));
        }
        lines.push(Line::from(spans));
    }
    let title = format!(" People ({}) ", app.people().len());
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title)),
        area,
    );
}

/// Your volume, unless it's full, for the title: ` · vol 70%`.
fn volume_text(percent: u8) -> String {
    if percent == 100 {
        String::new()
    } else {
        format!(" · vol {percent}%")
    }
}

/// The output latency compensation, if any, for titles: ` · offset +200 ms`.
fn offset_text(ms: i64) -> String {
    if ms == 0 {
        String::new()
    } else {
        format!(" · offset +{ms} ms")
    }
}

fn conn_spans(conn: Option<&ConnStatus>) -> Vec<Span<'static>> {
    let Some(conn) = conn else {
        return vec![Span::raw("connecting…").dim()];
    };
    let path = match conn.path {
        NetPath::Direct => Span::styled("Direct", Style::new().green()),
        NetPath::Relay => Span::styled("Relay", Style::new().yellow()),
        NetPath::Unknown => Span::raw("connecting…").dim(),
    };
    let mut spans = vec![path];
    if let Some(rtt) = conn.rtt {
        spans.push(Span::raw(format!(" · {}", rtt_text(rtt))).dim());
    }
    spans
}

fn rtt_text(rtt: Duration) -> String {
    let ms = rtt.as_secs_f64() * 1000.0;
    if ms < 10.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

fn render_input(app: &App, f: &mut Frame, area: Rect) {
    let block = Block::bordered().title(" > ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Scroll sideways so the cursor stays visible (one cell per char is close enough here).
    let width = inner.width.max(1) as usize;
    let skip = (app.cursor() + 1).saturating_sub(width);
    let visible: String = app.input().chars().skip(skip).take(width).collect();
    f.render_widget(Paragraph::new(visible), inner);
    let x = inner.x + (app.cursor() - skip).min(width - 1) as u16;
    f.set_cursor_position((x, inner.y));
}

/// The ticket alone, unboxed, so a mouse selection copies it cleanly.
fn render_ticket(app: &App, f: &mut Frame) {
    let text = vec![
        Line::from("Share this ticket. Friends join with: crabwave join <ticket>").bold(),
        Line::from("(It was also printed before the UI started. Esc goes back.)").dim(),
        Line::from(""),
        Line::from(app.ticket.as_str()),
    ];
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), f.area());
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::app::tests::state;
    use crabwave_core::protocol::{PeerId, TrackId};
    use crabwave_net::Remote;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn draw(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| render(app, f)).unwrap();
        terminal.backend().to_string()
    }

    fn host_app() -> App {
        let mut app = App::new(PeerId("eric".into()), "cw1abcdef".into(), true);
        app.set_roster(vec![
            PeerId("ana".into()),
            PeerId("bob".into()),
            PeerId("eric".into()),
        ]);
        app.set_connections(vec![
            ConnStatus {
                peer: Remote::Peer(PeerId("ana".into())),
                path: NetPath::Direct,
                rtt: Some(Duration::from_micros(2_500)),
            },
            ConnStatus {
                peer: Remote::Peer(PeerId("bob".into())),
                path: NetPath::Relay,
                rtt: Some(Duration::from_millis(84)),
            },
        ]);
        app
    }

    #[test]
    fn room_screen_shows_track_queue_chat_and_people() {
        let mut app = host_app();
        app.set_queue(state(
            Some(("Around the World", Some(false))),
            &["Next One"],
        ));
        app.set_download(TrackId("Next One".into()), Download::Ready);
        app.set_position(Some(30_500));
        app.chat(&PeerId("ana".into()), "hello room");
        let screen = draw(&app, 100, 24);

        for expected in [
            "you are eric · hosting",
            "▶ Around the World [1:01] · added by ana",
            "0:30 / 1:01 ━━━━",
            "Queue (1)",
            "1. ✓ Next One [1:01] · ana",
            "ana: hello room",
            "* in the room: ana, bob, eric",
            "Direct · 2.5 ms",
            "Relay · 84 ms",
            "eric         (you, host)",
            "!add <url or search>",
        ] {
            assert!(
                screen.contains(expected),
                "{expected:?} missing in\n{screen}"
            );
        }
    }

    #[test]
    fn joiner_sees_its_link_to_the_host() {
        let mut app = App::new(PeerId("ana".into()), "cw1abcdef".into(), false);
        app.set_host(PeerId("eric".into()));
        app.set_roster(vec![PeerId("ana".into()), PeerId("eric".into())]);
        app.set_connections(vec![ConnStatus {
            peer: Remote::Host,
            path: NetPath::Relay,
            rtt: Some(Duration::from_millis(40)),
        }]);
        app.set_queue(state(Some(("Song", Some(true))), &[]));
        app.set_position(Some(1_000));
        let screen = draw(&app, 100, 24);
        for expected in [
            "you are ana ",
            "link to host eric: Relay · 40 ms",
            "eric         (host)",
            "ana          (you)",
            "⏸ Song",
            "0:01 / 1:01 (paused)",
            "Queue (0)",
        ] {
            assert!(
                screen.contains(expected),
                "{expected:?} missing in\n{screen}"
            );
        }
        assert!(!screen.contains("hosting"));
    }

    #[test]
    fn waiting_and_empty_states() {
        let mut app = host_app();
        let screen = draw(&app, 100, 24);
        assert!(screen.contains("nothing playing"), "{screen}");

        app.set_queue(state(Some(("Song", None)), &[]));
        app.set_download(TrackId("Song".into()), Download::Downloading);
        let screen = draw(&app, 100, 24);
        assert!(
            screen.contains("waiting for everyone's download: 0/3 ready (you're downloading)"),
            "{screen}"
        );
    }

    #[test]
    fn people_show_who_has_the_current_track() {
        let mut app = host_app();
        app.set_queue(state(Some(("Song", None)), &[]));
        app.set_readiness(
            Some(TrackId("Song".into())),
            vec![PeerId("ana".into()), PeerId("eric".into())],
        );
        let screen = draw(&app, 100, 24);
        for expected in [
            "2/3 ready",
            "✓ ana ",
            "· bob ",
            "✓ eric         (you, host)",
        ] {
            assert!(
                screen.contains(expected),
                "{expected:?} missing in\n{screen}"
            );
        }

        // Readiness for another track (the queue moved on first) shows nothing yet.
        app.set_readiness(Some(TrackId("Old".into())), vec![PeerId("bob".into())]);
        let screen = draw(&app, 100, 24);
        assert!(screen.contains("0/3 ready"), "{screen}");
        assert!(!screen.contains('✓'), "{screen}");
    }

    #[test]
    fn offset_and_download_retries_are_shown() {
        let mut app = host_app();
        app.set_offset(200);
        app.set_volume(70);
        app.set_queue(state(Some(("Song", Some(false))), &["Flaky", "Broken"]));
        app.set_download(TrackId("Flaky".into()), Download::Retrying { failures: 2 });
        app.set_download(TrackId("Broken".into()), Download::Failed);
        let screen = draw(&app, 120, 24);
        for expected in [
            "you are eric · hosting · offset +200 ms · vol 70%",
            "(you, host) · offset +200 ms",
            "1. ↻ Flaky [1:01] · ana · failed 2×, retrying",
            "2. ✗ Broken [1:01] · ana · download failed",
        ] {
            assert!(
                screen.contains(expected),
                "{expected:?} missing in\n{screen}"
            );
        }
    }

    #[test]
    fn chat_follows_the_newest_lines() {
        let mut app = host_app();
        for i in 0..50 {
            app.info(format!("line {i}"));
        }
        let screen = draw(&app, 100, 24);
        assert!(screen.contains("line 49"), "{screen}");
        assert!(!screen.contains("line 10 "), "{screen}");
    }

    #[test]
    fn input_line_and_ticket_view() {
        let mut app = host_app();
        for c in "!add daft punk".chars() {
            app.on_key(crossterm::event::KeyEvent::from(
                crossterm::event::KeyCode::Char(c),
            ));
        }
        assert!(draw(&app, 60, 12).contains("│!add daft punk"));

        app.show_ticket();
        let screen = draw(&app, 60, 10);
        assert!(screen.contains("cw1abcdef"), "{screen}");
        assert!(!screen.contains("Queue"), "{screen}");
    }

    #[test]
    fn tiny_terminals_do_not_panic() {
        let mut app = host_app();
        app.set_queue(state(Some(("Song", Some(false))), &["a", "b"]));
        for (w, h) in [(1, 1), (10, 5), (30, 8), (200, 3)] {
            draw(&app, w, h);
        }
    }
}
