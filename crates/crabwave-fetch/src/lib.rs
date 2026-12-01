//! Resolves queries and downloads audio with yt-dlp into a local cache.
//!
//! Queries may come from other peers' chat later on, so they are always passed
//! after `--` and never through a shell.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crabwave_core::protocol::{TrackId, TrackRef};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::{Instant, MissedTickBehavior};

/// When a download is abandoned (yt-dlp killed, reported as a failure so the caller can
/// retry): a stalled network or a stuck extractor would otherwise hold the download slot
/// forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// No new bytes in the cache for this long. Counts from the start too, so it also
    /// covers yt-dlp hanging before the first byte (extracting, connecting).
    pub stall: Duration,
    /// The whole download, however it progresses.
    pub total: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            stall: Duration::from_secs(60),
            total: Duration::from_secs(15 * 60),
        }
    }
}

/// Audio files keyed by [`TrackId`], e.g. `~/.cache/crabwave/youtube_dQw4w9WgXcQ.webm`.
#[derive(Debug, Clone)]
pub struct Cache {
    dir: PathBuf,
    limits: Limits,
    /// Overrides [`program`] (tests).
    program: Option<OsString>,
}

impl Cache {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create cache dir {}", dir.display()))?;
        Ok(Self {
            dir,
            limits: Limits::default(),
            program: None,
        })
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Runs this executable instead of yt-dlp (tests use fake ones).
    pub fn with_program(mut self, program: impl Into<OsString>) -> Self {
        self.program = Some(program.into());
        self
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
    /// Fails (and kills yt-dlp) if it stalls or runs past the [`Limits`].
    pub async fn download(&self, track: &TrackRef) -> Result<PathBuf> {
        if let Some(path) = self.find(&track.id) {
            return Ok(path);
        }
        let template = self.dir.join(format!("{}.%(ext)s", stem(&track.id)));
        let mut child = Command::new(self.program.clone().unwrap_or_else(program))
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
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("could not run yt-dlp (run `crabwave doctor`)")?;
        // Drained as it comes, so a chatty yt-dlp can't block on a full pipe.
        let mut stderr = child.stderr.take().context("yt-dlp stderr")?;
        let stderr = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).trim().to_owned()
        });

        let Limits { stall, total } = self.limits;
        let started = Instant::now();
        let mut progress = (self.partial_bytes(&track.id), started);
        let mut poll = tokio::time::interval((stall / 4).min(Duration::from_secs(1)));
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let status = loop {
            tokio::select! {
                status = child.wait() => break status.context("waiting for yt-dlp")?,
                _ = poll.tick() => {
                    let now = Instant::now();
                    let bytes = self.partial_bytes(&track.id);
                    if bytes != progress.0 {
                        progress = (bytes, now);
                    }
                    let why = if now - progress.1 >= stall {
                        format!("no progress for {} s", stall.as_secs_f32())
                    } else if now - started >= total {
                        format!("took longer than {} s", total.as_secs_f32())
                    } else {
                        continue;
                    };
                    let _ = child.kill().await;
                    bail!("gave up downloading {}: {why}", track.title);
                }
            }
        };
        if !status.success() {
            bail!(
                "yt-dlp could not download {}: {}",
                track.title,
                stderr.await.unwrap_or_default()
            );
        }
        self.find(&track.id)
            .context("yt-dlp finished but the file is not in the cache")
    }

    /// Bytes on disk for `id` so far, partial files included: how a download's progress
    /// is measured without parsing yt-dlp's output.
    fn partial_bytes(&self, id: &TrackId) -> u64 {
        let prefix = format!("{}.", stem(id));
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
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

    /// A cache in a fresh temp dir whose yt-dlp is the shell script `body` (Unix only).
    #[cfg(unix)]
    fn fake_cache(name: &str, body: &str, limits: Limits) -> (Cache, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("crabwave-fetch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let script = dir.join("yt-dlp");
        // The output template follows `--output`; fake files take its place as `.webm`.
        let prelude = r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = --output ] && out=$2; shift; done
out=$(printf '%s' "$out" | sed 's/%(ext)s/webm/')
"#;
        std::fs::write(&script, format!("{prelude}{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cache = Cache::new(&cache_dir)
            .unwrap()
            .with_program(&script)
            .with_limits(limits);
        (cache, dir)
    }

    #[cfg(unix)]
    fn short_limits() -> Limits {
        Limits {
            stall: Duration::from_millis(400),
            total: Duration::from_secs(1),
        }
    }

    #[cfg(unix)]
    fn song() -> TrackRef {
        TrackRef {
            id: TrackId("youtube:abc".into()),
            url: "https://example.com/abc".into(),
            title: "Song".into(),
            duration_ms: Some(1_000),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hanging_yt_dlp_is_killed_and_reported() {
        let (cache, dir) = fake_cache("hang", "exec sleep 30", short_limits());
        let started = std::time::Instant::now();
        let err = cache.download(&song()).await.unwrap_err();
        assert!(format!("{err:#}").contains("no progress"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_download_that_trickles_forever_hits_the_total_limit() {
        let body = r#"while true; do echo x >> "$out.part"; sleep 0.05; done"#;
        let (cache, dir) = fake_cache("trickle", body, short_limits());
        let started = std::time::Instant::now();
        let err = cache.download(&song()).await.unwrap_err();
        assert!(format!("{err:#}").contains("took longer"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn downloads_still_succeed_and_fail_normally() {
        let body = r#"sleep 0.2; echo audio > "$out""#;
        let (cache, dir) = fake_cache("ok", body, short_limits());
        let path = cache.download(&song()).await.unwrap();
        assert_eq!(path.file_name().unwrap(), "youtube_abc.webm");
        std::fs::remove_dir_all(dir).unwrap();

        let (cache, dir) = fake_cache("err", "echo 'ERROR: gone' >&2; exit 1", short_limits());
        let err = cache.download(&song()).await.unwrap_err();
        assert!(format!("{err:#}").contains("ERROR: gone"), "{err:#}");
        std::fs::remove_dir_all(dir).unwrap();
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
