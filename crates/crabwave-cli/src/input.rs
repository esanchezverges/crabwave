//! What the user typed in a room: a chat line or a `!command`.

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
    let Some(command) = line.strip_prefix('!') else {
        return Input::Chat(line.to_owned());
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
        _ => Input::Invalid(format!("unknown command {line:?}, try !help")),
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
    }
}
