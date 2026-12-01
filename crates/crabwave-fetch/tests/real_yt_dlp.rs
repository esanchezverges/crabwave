//! Hits the network through the real yt-dlp. Run with `cargo test -- --ignored`.

use crabwave_core::protocol::{TrackId, TrackRef};
use crabwave_fetch::Cache;

#[tokio::test]
#[ignore = "needs network and yt-dlp"]
async fn resolves_and_downloads_a_real_track() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("crabwave-fetch-test-{}", std::process::id()));
    let cache = Cache::new(&dir)?;
    // "Me at the zoo": the first YouTube video, 19 s long and very stable.
    let track = cache
        .resolve("https://www.youtube.com/watch?v=jNQXAC9IVRw")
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

    // Search terms resolve through a YouTube search.
    let found = cache.resolve("me at the zoo jawed").await?;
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
    // extractor (which would fetch whatever it redirects to).
    for url in ["https://bandcamp.com/x", "https://www.youtube.com/about/"] {
        let err = cache.resolve(url).await.unwrap_err();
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
