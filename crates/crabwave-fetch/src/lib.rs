//! Resolves queries and downloads audio with yt-dlp into a local cache.
//!
//! Queries may come from other peers' chat later on, so they are always passed
//! after `--` and never through a shell.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use crabwave_core::protocol::{TrackId, TrackRef};
use serde::Deserialize;
use tokio::process::Command;

/// Audio files keyed by [`TrackId`], e.g. `~/.cache/crabwave/youtube_dQw4w9WgXcQ.webm`.
#[derive(Debug, Clone)]
pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create cache dir {}", dir.display()))?;
        Ok(Self { dir })
    }

    /// `%LOCALAPPDATA%\\crabwave` on Windows; `$XDG_CACHE_HOME/crabwave` or
    /// `~/.cache/crabwave` elsewhere.
    pub fn default_dir() -> PathBuf {
        let base = if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        } else {
            std::env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache")))
        };
        base.unwrap_or_else(std::env::temp_dir).join("crabwave")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The finished file for `id`, whatever extension yt-dlp picked.
    pub fn find(&self, id: &TrackId) -> Option<PathBuf> {
        let prefix = format!("{}.", stem(id));
        std::fs::read_dir(&self.dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                name.starts_with(&prefix) && !name.ends_with(".part") && !name.ends_with(".ytdl")
            })
    }

    /// Downloads the best audio-only stream for `track` unless it is already cached.
    pub async fn download(&self, track: &TrackRef) -> Result<PathBuf> {
        if let Some(path) = self.find(&track.id) {
            return Ok(path);
        }
        let template = self.dir.join(format!("{}.%(ext)s", stem(&track.id)));
        let out = Command::new(program())
            .args([
                "--format",
                "bestaudio/best",
                "--no-playlist",
                "--no-progress",
                "--quiet",
                "--no-warnings",
            ])
            .arg("--output")
            .arg(&template)
            .arg("--")
            .arg(&track.url)
            .output()
            .await
            .context("could not run yt-dlp (run `crabwave doctor`)")?;
        if !out.status.success() {
            bail!(
                "yt-dlp could not download {}: {}",
                track.title,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        self.find(&track.id)
            .context("yt-dlp finished but the file is not in the cache")
    }
}

/// The yt-dlp executable: `$CRABWAVE_YTDLP` if set, else `yt-dlp` from `PATH`.
pub fn program() -> std::ffi::OsString {
    std::env::var_os("CRABWAVE_YTDLP").unwrap_or_else(|| "yt-dlp".into())
}

/// Filesystem-safe name for a track id (`youtube:abc-_1` → `youtube_abc-_1`).
fn stem(id: &TrackId) -> String {
    id.0.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Turns a URL or search terms into a [`TrackRef`] (first search result on YouTube).
pub async fn resolve(query: &str) -> Result<TrackRef> {
    let out = Command::new(program())
        .args([
            "--dump-json",
            "--no-playlist",
            "--no-warnings",
            "--default-search",
            "ytsearch",
            "--",
        ])
        .arg(query)
        .output()
        .await
        .context("could not run yt-dlp (run `crabwave doctor`)")?;
    if !out.status.success() {
        bail!(
            "yt-dlp could not resolve {query:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout
        .lines()
        .find(|l| !l.trim().is_empty())
        .with_context(|| format!("no results for {query:?}"))?;
    parse_info(first)
}

/// Parses one line of `yt-dlp --dump-json` output.
pub fn parse_info(json: &str) -> Result<TrackRef> {
    #[derive(Deserialize)]
    struct Info {
        id: String,
        extractor_key: String,
        webpage_url: String,
        title: String,
        duration: Option<f64>,
    }
    let info: Info = serde_json::from_str(json).context("unexpected yt-dlp output")?;
    Ok(TrackRef {
        id: TrackId(format!("{}:{}", info.extractor_key.to_lowercase(), info.id)),
        url: info.webpage_url,
        title: info.title,
        duration_ms: info.duration.map(|s| (s * 1000.0).round() as i64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_yt_dlp_info() {
        let json = r#"{"id":"dQw4w9WgXcQ","extractor_key":"Youtube","webpage_url":"https://www.youtube.com/watch?v=dQw4w9WgXcQ","title":"Song","duration":212.5,"formats":[]}"#;
        let t = parse_info(json).unwrap();
        assert_eq!(t.id, TrackId("youtube:dQw4w9WgXcQ".into()));
        assert_eq!(t.duration_ms, Some(212_500));
        assert_eq!(t.title, "Song");
    }

    #[test]
    fn live_streams_have_no_duration() {
        let json = r#"{"id":"x","extractor_key":"Twitch","webpage_url":"u","title":"t"}"#;
        assert_eq!(parse_info(json).unwrap().duration_ms, None);
    }

    #[test]
    fn stems_are_filesystem_safe() {
        assert_eq!(stem(&TrackId("youtube:a-_1".into())), "youtube_a-_1");
        assert_eq!(
            stem(&TrackId("x:../../etc/passwd".into())),
            "x_______etc_passwd"
        );
    }

    #[test]
    fn find_ignores_partial_downloads() {
        let dir = std::env::temp_dir().join(format!("crabwave-cache-test-{}", std::process::id()));
        let cache = Cache::new(&dir).unwrap();
        let id = TrackId("youtube:abc".into());
        std::fs::write(dir.join("youtube_abc.webm.part"), b"").unwrap();
        assert_eq!(cache.find(&id), None);
        std::fs::write(dir.join("youtube_abc.webm"), b"").unwrap();
        assert_eq!(cache.find(&id), Some(dir.join("youtube_abc.webm")));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
