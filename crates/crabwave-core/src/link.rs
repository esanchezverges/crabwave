//! Which links a room accepts: `https` URLs on known music sites only. Every peer downloads
//! every queued link, so an open policy would let any member make all peers fetch arbitrary
//! URLs (LAN hosts, cloud metadata endpoints) and reveal their IP addresses to any server.
//!
//! The parser is deliberately strict instead of complete: anything a URL parser might read
//! differently from yt-dlp (userinfo, ports, IP literals, percent-encoding or backslashes in
//! the host, punycode, non-ASCII) is refused rather than normalized. Search terms never get
//! here as URLs: the resolving peer passes them to yt-dlp as `ytsearch1:<terms>`.

/// Hosts a link may point to. `*.` allows exactly one extra label in front (artist pages on
/// Bandcamp). Extend here.
pub const ALLOWED_HOSTS: &[&str] = &[
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "music.youtube.com",
    "youtu.be",
    "soundcloud.com",
    "www.soundcloud.com",
    "m.soundcloud.com",
    "bandcamp.com",
    "*.bandcamp.com",
];

/// Extractors a [`TrackId`](crate::protocol::TrackId) may name (`youtube:<id>`, ...): the
/// sites above. Ids from any other extractor (yt-dlp's generic one, album or playlist
/// extractors) are refused.
pub const ALLOWED_ID_PREFIXES: &[&str] = &["youtube:", "soundcloud:", "bandcamp:"];

/// Whether a track id names one of the allowed extractors, with a non-empty id after it.
pub fn is_allowed_id(id: &str) -> bool {
    ALLOWED_ID_PREFIXES
        .iter()
        .any(|p| id.strip_prefix(p).is_some_and(|rest| !rest.is_empty()))
}

/// Shown when a link is refused.
pub const ALLOWED_DESCRIPTION: &str =
    "https links from YouTube (youtube.com, youtu.be, music.youtube.com), SoundCloud or Bandcamp";

/// Whether `url` is an allowed link: `https://<allowed host><path>`.
pub fn is_allowed(url: &str) -> bool {
    host(url).is_some_and(host_allowed)
}

/// The host of a strictly well-formed `https://` URL, lowercased; `None` if it is anything
/// else.
fn host(url: &str) -> Option<String> {
    if !url.bytes().all(|b| b.is_ascii_graphic()) || url.contains('\\') {
        return None;
    }
    let rest = url.strip_prefix("https://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = rest[..end].to_ascii_lowercase();
    // Labels of letters, digits and inner hyphens only: no userinfo (@), port (:), IPv6
    // ([), percent-encoding, empty labels or trailing dot, punycode.
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
            && !l.starts_with("xn--")
    };
    (host.len() <= 253 && host.split('.').all(label_ok)).then_some(host)
}

fn host_allowed(host: String) -> bool {
    ALLOWED_HOSTS
        .iter()
        .any(|allowed| match allowed.strip_prefix("*.") {
            Some(domain) => host
                .strip_suffix(domain)
                .and_then(|sub| sub.strip_suffix('.'))
                .is_some_and(|sub| !sub.is_empty() && !sub.contains('.')),
            None => host == *allowed,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn music_site_links_are_allowed() {
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com/watch?v=dQw4w9WgXcQ&t=1",
            "https://m.youtube.com/watch?v=x",
            "https://music.youtube.com/watch?v=x",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://YouTu.be/x",
            "https://soundcloud.com/artist/track",
            "https://www.soundcloud.com/artist/track",
            "https://bandcamp.com/x",
            "https://artist-name.bandcamp.com/track/song",
            "https://youtube.com",
            "https://youtube.com?x#y",
        ] {
            assert!(is_allowed(url), "{url}");
        }
    }

    #[test]
    fn ids_must_come_from_allowed_extractors() {
        for id in ["youtube:dQw4w9WgXcQ", "soundcloud:123", "bandcamp:456"] {
            assert!(is_allowed_id(id), "{id}");
        }
        for id in [
            "generic:x",
            "youtube:",
            "bandcampalbum:1",
            "soundcloudset:1",
            "x",
            "",
        ] {
            assert!(!is_allowed_id(id), "{id}");
        }
    }

    #[test]
    fn everything_else_is_refused() {
        for url in [
            // Scheme.
            "http://www.youtube.com/watch?v=x",
            "HTTPS://www.youtube.com/watch?v=x",
            "file:///etc/passwd",
            "ytsearch:hello",
            "//www.youtube.com/x",
            "www.youtube.com/watch?v=x",
            // Other hosts and look-alikes.
            "https://example.com/a.mp3",
            "https://youtube.com.evil.com/x",
            "https://evilyoutube.com/x",
            "https://www.youtube.co/x",
            "https://a.b.bandcamp.com/x",
            "https://.bandcamp.com/x",
            "https://xn--ytube-xxx.com/x",
            "https://xn--artist.bandcamp.com/x",
            // Userinfo, ports, IP literals.
            "https://www.youtube.com@169.254.169.254/latest",
            "https://user:pw@youtube.com/x",
            "https://youtube.com:8443/x",
            "https://youtube.com:443/x",
            "https://127.0.0.1/x",
            "https://[::1]/x",
            "https://2130706433/x",
            // Encodings and oddities parsers disagree on.
            "https://you%74ube.com/x",
            "https://youtube.com\\@evil.com/x",
            "https:\\\\youtube.com/x",
            "https://youtube.com./x",
            "https://youtube..com/x",
            "https://-youtube.com/x",
            "https://youtübe.com/x",
            "https://youtube.com/x y",
            "https://youtube.com/\u{7f}",
            "https:///youtube.com/x",
            "",
        ] {
            assert!(!is_allowed(url), "{url:?}");
        }
    }
}
