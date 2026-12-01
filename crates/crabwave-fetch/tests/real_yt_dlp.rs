//! Hits the network through the real yt-dlp. Run with `cargo test -- --ignored`.

use crabwave_fetch::{Cache, resolve};

#[tokio::test]
#[ignore = "needs network and yt-dlp"]
async fn resolves_and_downloads_a_real_track() -> anyhow::Result<()> {
    // "Me at the zoo": the first YouTube video, 19 s long and very stable.
    let track = resolve("https://www.youtube.com/watch?v=jNQXAC9IVRw").await?;
    assert_eq!(track.id.0, "youtube:jNQXAC9IVRw");
    assert!(track.duration_ms.is_some());

    let dir = std::env::temp_dir().join(format!("crabwave-fetch-test-{}", std::process::id()));
    let cache = Cache::new(&dir)?;
    let path = cache.download(&track).await?;
    assert!(std::fs::metadata(&path)?.len() > 10_000);
    assert_eq!(
        cache.download(&track).await?,
        path,
        "second call hits the cache"
    );
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
