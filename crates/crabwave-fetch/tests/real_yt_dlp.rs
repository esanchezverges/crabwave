//! Hits the network through the real yt-dlp. Run with `cargo test -- --ignored`.

use crabwave_core::protocol::{DEFAULT_ROOM_MAX_TRACK_MS, TrackId, TrackRef};
use crabwave_fetch::Cache;

#[tokio::test]
#[ignore = "needs network and yt-dlp"]
async fn resolves_and_downloads_a_real_track() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("crabwave-fetch-test-{}", std::process::id()));
    let cache = Cache::new(&dir)?;
    // "Me at the zoo": the first YouTube video, 19 s long and very stable.
    let track = cache
        .resolve(
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            DEFAULT_ROOM_MAX_TRACK_MS,
        )
        .await?;
    assert_eq!(track.id.0, "youtube:jNQXAC9IVRw");
    assert!(track.duration_ms.is_some());

    let path = cache.download(&track).await?;
    assert!(std::fs::metadata(&path)?.len() > 10_000);
    assert_eq!(
        cache.download(&track).await?,
        path,
        "second call hits the cache"
    );

    // Links that also name a playlist (radio, share links) resolve to the plain video.
    for url in [
        "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=RDjNQXAC9IVRw&index=3",
        "https://youtu.be/jNQXAC9IVRw?list=RDjNQXAC9IVRw&si=abc",
        "https://music.youtube.com/watch?v=jNQXAC9IVRw&list=RDjNQXAC9IVRw",
    ] {
        assert_eq!(
            cache.resolve(url, DEFAULT_ROOM_MAX_TRACK_MS).await?.id,
            track.id,
            "{url}"
        );
    }
    let err = cache
        .resolve(
            "https://www.youtube.com/playlist?list=PLbpi6ZahtOH6Ar_3GPy3workWXwwStAsS",
            DEFAULT_ROOM_MAX_TRACK_MS,
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("not channels"), "{err:#}");
    // `resolve` takes single tracks; playlists are listed, without downloading anything.
    let playlist = cache
        .list_playlist(
            "https://www.youtube.com/playlist?list=PLbpi6ZahtOH6Ar_3GPy3workWXwwStAsS",
            DEFAULT_ROOM_MAX_TRACK_MS,
        )
        .await?;
    assert!(!playlist.tracks.is_empty(), "{playlist:?}");
    for t in &playlist.tracks {
        assert!(t.id.0.starts_with("youtube:") && t.is_acceptable(), "{t:?}");
    }

    // Search terms resolve through a YouTube search.
    let found = cache
        .resolve("me at the zoo jawed", DEFAULT_ROOM_MAX_TRACK_MS)
        .await?;
    assert!(found.id.0.starts_with("youtube:"), "{found:?}");

    // The same id with a link to another video: refused, nothing cached under that id.
    let poisoned = TrackRef {
        id: TrackId("youtube:jNQXAC9IVRx".into()),
        ..track
    };
    let err = cache.download(&poisoned).await.unwrap_err();
    assert!(format!("{err:#}").contains("does not lead"), "{err:#}");
    assert_eq!(cache.find(&poisoned.id), None);

    // Allowed host, but no allowed extractor for the page: never handed to the generic
    // extractor (which would fetch whatever it redirects to). (YouTube pages that aren't
    // a video are already refused before yt-dlp runs.)
    for url in ["https://bandcamp.com/x", "https://soundcloud.com/"] {
        let err = cache
            .resolve(url, DEFAULT_ROOM_MAX_TRACK_MS)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("Unsupported URL") || err.contains("No suitable extractor"),
            "{url}: {err}"
        );
        assert!(!err.contains("[generic]"), "{url}: {err}");
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
