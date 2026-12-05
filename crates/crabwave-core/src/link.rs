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

/// YouTube hosts whose links name a video in `?v=` (or `/shorts/<id>`, `/embed/<id>`).
const YOUTUBE_HOSTS: &[&str] = &[
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "music.youtube.com",
];

/// What to resolve for an allowed link: one track. YouTube links become the plain video
/// (`https://www.youtube.com/watch?v=<id>`), dropping a playlist (`list=`, `index=`, radio
/// and share parameters) that yt-dlp would otherwise treat as the whole playlist. `None` if
/// the link isn't allowed, or is a YouTube link without a single video (a playlist or
/// channel). Other sites' links are returned as they are.
pub fn single_track(url: &str) -> Option<String> {
    let host = host(url)?;
    if !host_allowed(host.clone()) {
        return None;
    }
    let rest = &url["https://".len() + host.len()..];
    let rest = rest.split('#').next().unwrap_or_default();
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let id = if host == "youtu.be" {
        path.strip_prefix('/')?.split('/').next()?
    } else if YOUTUBE_HOSTS.contains(&host.as_str()) {
        match path.trim_end_matches('/') {
            "/watch" => query.split('&').find_map(|p| p.strip_prefix("v="))?,
            p => ["/shorts/", "/embed/"]
                .iter()
                .find_map(|prefix| p.strip_prefix(prefix))?,
        }
    } else {
        return Some(url.to_owned());
    };
    let is_video_id = id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    is_video_id.then(|| format!("https://www.youtube.com/watch?v={id}"))
}

/// The YouTube playlist an allowed link names (`list=<id>`, on `playlist`, `watch` or
/// `youtu.be` links), as `https://www.youtube.com/playlist?list=<id>`. `None` for other
/// links, and for lists that aren't a fixed list of videos one can share: mixes and radios
/// (`RD…`, generated per listener and nearly endless), and the signed-in user's own
/// liked videos, liked music and watch later (`LL`, `LM`, `WL`).
pub fn youtube_playlist(url: &str) -> Option<String> {
    let host = host(url)?;
    if !host_allowed(host.clone())
        || !(host == "youtu.be" || YOUTUBE_HOSTS.contains(&host.as_str()))
    {
        return None;
    }
    let rest = &url["https://".len() + host.len()..];
    let rest = rest.split('#').next().unwrap_or_default();
    let (_, query) = rest.split_once('?')?;
    let list = query.split('&').find_map(|p| p.strip_prefix("list="))?;
    let is_list_id = (2..=64).contains(&list.len())
        && list
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let personal = ["LL", "LM", "WL"].contains(&list);
    (is_list_id && !personal && !list.starts_with("RD"))
        .then(|| format!("https://www.youtube.com/playlist?list={list}"))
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
    fn youtube_links_resolve_to_the_plain_video() {
        let video = Some("https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string());
        for url in [
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=RDjNQXAC9IVRw&index=3",
            "https://www.youtube.com/watch?list=PLx&v=jNQXAC9IVRw&start_radio=1&pp=abc",
            "https://youtu.be/jNQXAC9IVRw?list=PLx&si=Xyz123",
            "https://youtu.be/jNQXAC9IVRw?t=42",
            "https://music.youtube.com/watch?v=jNQXAC9IVRw&list=RDAMVMx",
            "https://m.youtube.com/watch?v=jNQXAC9IVRw#t=1",
            "https://www.youtube.com/shorts/jNQXAC9IVRw",
            "https://YOUTUBE.com/watch?v=jNQXAC9IVRw",
        ] {
            assert_eq!(single_track(url), video, "{url}");
        }
        // Not one video: refused.
        for url in [
            "https://www.youtube.com/playlist?list=PLx",
            "https://music.youtube.com/playlist?list=OLAKx",
            "https://www.youtube.com/@channel",
            "https://www.youtube.com/watch?list=PLx",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=jNQXAC9IVR%77",
            "https://youtu.be/",
            "https://example.com/watch?v=jNQXAC9IVRw",
        ] {
            assert_eq!(single_track(url), None, "{url}");
        }
        // Other sites: unchanged.
        let sc = "https://soundcloud.com/artist/track?in=artist/sets/x";
        assert_eq!(single_track(sc).as_deref(), Some(sc));
    }

    #[test]
    fn youtube_playlists_are_recognized() {
        let pl = |id: &str| Some(format!("https://www.youtube.com/playlist?list={id}"));
        for (url, list) in [
            (
                "https://www.youtube.com/playlist?list=PLabc-_123",
                "PLabc-_123",
            ),
            (
                "https://music.youtube.com/playlist?list=OLAK5uy_x",
                "OLAK5uy_x",
            ),
            ("https://m.youtube.com/playlist?si=1&list=PLx#top", "PLx"),
            (
                "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=PLx&index=3",
                "PLx",
            ),
            ("https://youtu.be/jNQXAC9IVRw?list=PLx&si=Xyz123", "PLx"),
        ] {
            assert_eq!(youtube_playlist(url), pl(list), "{url}");
        }
        for url in [
            // Mixes and radios, personal lists.
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=RDjNQXAC9IVRw&index=3",
            "https://music.youtube.com/watch?v=jNQXAC9IVRw&list=RDAMVMx",
            "https://www.youtube.com/playlist?list=LL",
            "https://www.youtube.com/playlist?list=WL",
            "https://music.youtube.com/playlist?list=LM",
            // No list, or a malformed one.
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            "https://www.youtube.com/playlist?list=",
            "https://www.youtube.com/playlist?list=P",
            "https://www.youtube.com/playlist?list=PL%41",
            "https://www.youtube.com/playlist#list=PLx",
            // Other sites.
            "https://soundcloud.com/a/sets/b?list=PLx",
            "https://example.com/playlist?list=PLx",
            "http://www.youtube.com/playlist?list=PLx",
        ] {
            assert_eq!(youtube_playlist(url), None, "{url}");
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
