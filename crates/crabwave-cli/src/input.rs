//! What the user typed in a room: a chat line or a `!command`.

use crabwave_core::peer::MAX_OUTPUT_LATENCY_MS;
use crabwave_core::protocol::{MAX_TRACK_MS, MIN_ROOM_MAX_TRACK_MS, format_length};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Chat(String),
    /// Search terms or a URL, resolved locally before asking the leader to queue it.
    Add(String),
    /// Queue the rest of the playlist the last `!add`ed video came from.
    Yes,
    /// Don't.
    No,
    Skip,
    Pause,
    Resume,
    Queue,
    /// Show the room ticket again.
    Ticket,
    /// Delete downloaded tracks that aren't queued.
    ClearCache,
    /// Host only: remove someone from the room.
    Kick(String),
    /// Show (`None`) or set the output latency compensation, in ms.
    Offset(Option<i64>),
    /// Show (`None`) or set your own volume, 0 to 100 %.
    Volume(Option<u8>),
    /// Show (`None`) or, host only, set the room's track length limit, in ms.
    MaxLength(Option<i64>),
    Help,
    Quit,
    /// A mistyped command, with what to tell the user. Never sent as chat.
    Invalid(String),
    Empty,
}

pub const HELP: &str = "\
commands:
  !add <url or search terms>   queue a track, or a whole YouTube playlist
  !yes / !no                   queue the rest of the playlist a video came from, or not
  !skip                        skip the current track
  !pause / !resume             pause or resume for everyone
  !queue                       show the queue
  /ticket                      show the room ticket to share
  /clear-cache                 delete downloaded tracks that aren't in the queue
  /kick <name>                 (host) remove someone from the room
  /offset [ms]                 play ms ahead for slow audio (Bluetooth: ~150-250)
  /volume [0-100]              your volume (only yours); alone, shows it
  /maxlength [length]          show the longest track the room takes; (host) set it: 3h, 90m, 1h30m
  /quit                        leave the room (or Ctrl-C)
anything else is sent as chat.";

pub fn parse(line: &str) -> Input {
    let line = line.trim();
    if line.is_empty() {
        return Input::Empty;
    }
    match line {
        "/quit" => return Input::Quit,
        "/ticket" => return Input::Ticket,
        "/help" => return Input::Help,
        "/clear-cache" => return Input::ClearCache,
        "/kick" => return Input::Invalid("usage: /kick <name>".into()),
        _ => {}
    }
    if let Some(name) = line.strip_prefix("/kick ") {
        return Input::Kick(name.trim().to_owned());
    }
    let is_command = |name: &str| {
        line.strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    };
    let command = match line.strip_prefix('!') {
        Some(command) => command,
        // `/offset`, `/volume` and `/maxlength` are commands, like `/ticket`; other slash
        // lines stay chat.
        None if is_command("/offset") || is_command("/volume") || is_command("/maxlength") => {
            &line[1..]
        }
        None => return Input::Chat(line.to_owned()),
    };
    let (name, rest) = command
        .split_once(char::is_whitespace)
        .map_or((command, ""), |(n, r)| (n, r.trim()));
    match (name, rest) {
        ("add" | "a", "") => Input::Invalid("usage: !add <url or search terms>".into()),
        ("add" | "a", query) => Input::Add(query.to_owned()),
        ("yes" | "y", "") => Input::Yes,
        ("no" | "n", "") => Input::No,
        ("skip" | "s", "") => Input::Skip,
        ("pause" | "p", "") => Input::Pause,
        ("resume" | "r", "") => Input::Resume,
        ("queue" | "q", "") => Input::Queue,
        ("help" | "h", "") => Input::Help,
        ("ticket" | "t", "") => Input::Ticket,
        ("clear-cache", "") => Input::ClearCache,
        ("quit", "") => Input::Quit,
        ("volume" | "vol", "") => Input::Volume(None),
        ("volume" | "vol", percent) => match parse_volume(percent) {
            Ok(percent) => Input::Volume(Some(percent)),
            Err(why) => Input::Invalid(why),
        },
        ("offset", "") => Input::Offset(None),
        ("offset", ms) => match parse_offset(ms) {
            Ok(ms) => Input::Offset(Some(ms)),
            Err(why) => Input::Invalid(why),
        },
        ("maxlength", "") => Input::MaxLength(None),
        ("maxlength", length) => match parse_length(length) {
            Ok(ms) => Input::MaxLength(Some(ms)),
            Err(why) => Input::Invalid(why),
        },
        _ => Input::Invalid(format!("unknown command {line:?}, try !help")),
    }
}

/// A volume, as typed (`70` or `70%`): 0 to 100.
pub fn parse_volume(text: &str) -> Result<u8, String> {
    let digits = text.trim().trim_end_matches('%').trim_end();
    match digits.parse::<u8>() {
        Ok(percent) if percent <= 100 => Ok(percent),
        _ => Err("volume must be 0 to 100 (%)".into()),
    }
}

/// An output latency in ms, as typed (`200` or `200ms`): 0 to
/// [`MAX_OUTPUT_LATENCY_MS`]. Negative values are refused: they would mean playing *behind*
/// the room, which only makes sense to match someone else's slow output, and they should
/// set their own offset instead.
pub fn parse_offset(text: &str) -> Result<i64, String> {
    let digits = text.trim().trim_end_matches("ms").trim_end();
    match digits.parse::<i64>() {
        Ok(ms) if (0..=MAX_OUTPUT_LATENCY_MS).contains(&ms) => Ok(ms),
        _ => Err(format!(
            "offset must be 0 to {MAX_OUTPUT_LATENCY_MS} ms: how late your speakers or headphones play (Bluetooth: ~150-250)"
        )),
    }
}

/// A room's track length limit, as typed: hours and minutes (`3h`, `90m`, `90min`, `1h30m`,
/// `1h 30m`), or a bare number of minutes. [`MIN_ROOM_MAX_TRACK_MS`] to [`MAX_TRACK_MS`].
pub fn parse_length(text: &str) -> Result<i64, String> {
    let error = || {
        format!(
            "track length must be {} to {}, like 3h, 90m or 1h30m",
            format_length(MIN_ROOM_MAX_TRACK_MS),
            format_length(MAX_TRACK_MS)
        )
    };
    let text: String = text.split_whitespace().collect::<String>().to_lowercase();
    let minutes = if let Ok(minutes) = text.parse::<i64>() {
        minutes
    } else {
        let (hours, rest) = match text.split_once('h') {
            Some((h, rest)) => (h.parse::<i64>().map_err(|_| error())?, rest),
            None => (0, text.as_str()),
        };
        let rest = rest.trim_end_matches("min").trim_end_matches('m');
        let minutes = match rest {
            "" => 0,
            m => m.parse::<i64>().map_err(|_| error())?,
        };
        hours
            .checked_mul(60)
            .and_then(|h| h.checked_add(minutes))
            .ok_or_else(error)?
    };
    match minutes.checked_mul(60_000) {
        Some(ms) if (MIN_ROOM_MAX_TRACK_MS..=MAX_TRACK_MS).contains(&ms) => Ok(ms),
        _ => Err(error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_chat() {
        assert_eq!(parse("  hello there "), Input::Chat("hello there".into()));
        assert_eq!(parse("   "), Input::Empty);
    }

    #[test]
    fn commands() {
        assert_eq!(
            parse("!add daft punk  around the world"),
            Input::Add("daft punk  around the world".into())
        );
        assert_eq!(
            parse("!a https://x.y/z"),
            Input::Add("https://x.y/z".into())
        );
        assert_eq!(parse("!yes"), Input::Yes);
        assert_eq!(parse("!n"), Input::No);
        assert_eq!(parse("!skip"), Input::Skip);
        assert_eq!(parse("!pause"), Input::Pause);
        assert_eq!(parse("!resume"), Input::Resume);
        assert_eq!(parse("!queue"), Input::Queue);
        assert_eq!(parse("/quit"), Input::Quit);
        assert_eq!(parse("!quit"), Input::Quit);
        assert_eq!(parse("/ticket"), Input::Ticket);
        assert_eq!(parse("/kick  ana-2 "), Input::Kick("ana-2".into()));
        assert!(matches!(parse("/kick"), Input::Invalid(_)));
        assert_eq!(parse("!ticket"), Input::Ticket);
        assert_eq!(parse("/help"), Input::Help);
        assert_eq!(parse("/clear-cache"), Input::ClearCache);
        assert_eq!(parse("!clear-cache"), Input::ClearCache);
    }

    #[test]
    fn mistakes_are_not_sent_as_chat() {
        assert!(matches!(parse("!add"), Input::Invalid(_)));
        assert!(matches!(parse("!add   "), Input::Invalid(_)));
        assert!(matches!(parse("!skip now"), Input::Invalid(_)));
        assert!(matches!(parse("!dance"), Input::Invalid(_)));
        assert!(matches!(parse("!ticket please"), Input::Invalid(_)));
        // Other slash lines are chat, as before.
        assert_eq!(parse("/shrug"), Input::Chat("/shrug".into()));
        assert_eq!(parse("/offsets"), Input::Chat("/offsets".into()));
    }

    #[test]
    fn volume() {
        assert_eq!(parse("/volume"), Input::Volume(None));
        assert_eq!(parse("/volume 70"), Input::Volume(Some(70)));
        assert_eq!(parse("/volume 70%"), Input::Volume(Some(70)));
        assert_eq!(parse("!vol 0"), Input::Volume(Some(0)));
        assert_eq!(parse("/volume 100"), Input::Volume(Some(100)));
        for bad in [
            "/volume -5",
            "/volume 101",
            "/volume 300",
            "/volume loud",
            "/volume 5.5",
        ] {
            assert!(matches!(parse(bad), Input::Invalid(_)), "{bad}");
        }
        assert_eq!(parse("/volumes"), Input::Chat("/volumes".into()));
    }

    #[test]
    fn offset() {
        assert_eq!(parse("/offset"), Input::Offset(None));
        assert_eq!(parse("/offset 200"), Input::Offset(Some(200)));
        assert_eq!(parse("!offset 150ms"), Input::Offset(Some(150)));
        assert_eq!(parse("/offset 150 ms"), Input::Offset(Some(150)));
        assert_eq!(parse("/offset 0"), Input::Offset(Some(0)));
        assert_eq!(parse("/offset 1000"), Input::Offset(Some(1000)));
        for bad in ["/offset -50", "/offset 1001", "/offset lots", "/offset 1.5"] {
            assert!(matches!(parse(bad), Input::Invalid(_)), "{bad}");
        }
    }

    #[test]
    fn track_lengths() {
        let min = 60_000;
        assert_eq!(parse("/maxlength"), Input::MaxLength(None));
        assert_eq!(parse("/maxlength 3h"), Input::MaxLength(Some(180 * min)));
        assert_eq!(parse("!maxlength 90m"), Input::MaxLength(Some(90 * min)));
        assert!(matches!(parse("/maxlength soon"), Input::Invalid(_)));
        assert_eq!(parse("/maxlengths"), Input::Chat("/maxlengths".into()));
        for (text, minutes) in [
            ("3h", 180),
            ("90", 90),
            ("90m", 90),
            ("90 min", 90),
            ("1h30m", 90),
            ("1h 30m", 90),
            ("1H30", 90),
            ("12h", 720),
            ("1m", 1),
        ] {
            assert_eq!(parse_length(text), Ok(minutes * min), "{text}");
        }
        for text in [
            "",
            "0",
            "0h",
            "12h1m",
            "13h",
            "-5",
            "h",
            "1.5h",
            "3 hours",
            "99999999999999h",
        ] {
            assert!(parse_length(text).is_err(), "{text}");
        }
    }
}
