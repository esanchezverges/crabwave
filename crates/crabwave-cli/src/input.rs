//! What the user typed in a room: a chat line or a `!command`.

use crabwave_core::peer::MAX_OUTPUT_LATENCY_MS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Chat(String),
    /// Search terms or a URL, resolved locally before asking the leader to queue it.
    Add(String),
    Skip,
    Pause,
    Resume,
    Queue,
    /// Show the room ticket again.
    Ticket,
    /// Host only: remove someone from the room.
    Kick(String),
    /// Show (`None`) or set the output latency compensation, in ms.
    Offset(Option<i64>),
    Help,
    Quit,
    /// A mistyped command, with what to tell the user. Never sent as chat.
    Invalid(String),
    Empty,
}

pub const HELP: &str = "\
commands:
  !add <url or search terms>   queue a track
  !skip                        skip the current track
  !pause / !resume             pause or resume for everyone
  !queue                       show the queue
  /ticket                      show the room ticket to share
  /kick <name>                 (host) remove someone from the room
  /offset [ms]                 play ms ahead for slow audio (Bluetooth: ~150-250)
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
        "/kick" => return Input::Invalid("usage: /kick <name>".into()),
        _ => {}
    }
    if let Some(name) = line.strip_prefix("/kick ") {
        return Input::Kick(name.trim().to_owned());
    }
    let command = match (line.strip_prefix('!'), line.strip_prefix("/offset")) {
        (Some(command), _) => command,
        // `/offset` is local, like `/ticket`; other slash lines stay chat.
        (None, Some(rest)) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
            &line[1..]
        }
        _ => return Input::Chat(line.to_owned()),
    };
    let (name, rest) = command
        .split_once(char::is_whitespace)
        .map_or((command, ""), |(n, r)| (n, r.trim()));
    match (name, rest) {
        ("add" | "a", "") => Input::Invalid("usage: !add <url or search terms>".into()),
        ("add" | "a", query) => Input::Add(query.to_owned()),
        ("skip" | "s", "") => Input::Skip,
        ("pause" | "p", "") => Input::Pause,
        ("resume" | "r", "") => Input::Resume,
        ("queue" | "q", "") => Input::Queue,
        ("help" | "h", "") => Input::Help,
        ("ticket" | "t", "") => Input::Ticket,
        ("quit", "") => Input::Quit,
        ("offset", "") => Input::Offset(None),
        ("offset", ms) => match parse_offset(ms) {
            Ok(ms) => Input::Offset(Some(ms)),
            Err(why) => Input::Invalid(why),
        },
        _ => Input::Invalid(format!("unknown command {line:?}, try !help")),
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
}
