//! Resolves queries and downloads audio with yt-dlp into a local cache.
//!
//! Queries may come from other peers' chat later on, so they are always passed
//! after `--` and never through a shell.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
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

    /// The finished file for `id`, whatever extension yt-dlp picked: exactly
    /// `<stem>.<ext>` with a plain alphanumeric extension, so leftovers like `.webm.part`,
    /// `.part-Frag1` or `.ytdl` never count. (Downloads also land here only once complete:
    /// see [`Cache::download`].)
    pub fn find(&self, id: &TrackId) -> Option<PathBuf> {
        let stem = stem(id);
        std::fs::read_dir(&self.dir)
            .ok()?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .find(|p| is_finished(p, &stem))
    }

    /// Downloads the best audio-only stream for `track` unless it is already cached.
    ///
    /// yt-dlp writes into a private directory for this attempt; the finished file is then
    /// renamed into the cache, so a half-done download is never taken for a track. If it
    /// stalls or runs past the [`Limits`] (or this future is dropped), yt-dlp and anything it
    /// started (ffmpeg) are killed and the attempt's files deleted.
    pub async fn download(&self, track: &TrackRef) -> Result<PathBuf> {
        if let Some(path) = self.find(&track.id) {
            return Ok(path);
        }
        let stem = stem(&track.id);
        let mut attempt = Attempt::new(&self.dir, &stem)?;
        let mut command = Command::new(self.program.clone().unwrap_or_else(program));
        command
            .args([
                "--format",
                "bestaudio/best",
                "--no-playlist",
                "--no-progress",
                "--quiet",
                "--no-warnings",
            ])
            .arg("--output")
            .arg(attempt.dir.join(format!("{stem}.%(ext)s")))
            .arg("--")
            .arg(&track.url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        tree::prepare(&mut command);
        let mut child = command
            .spawn()
            .context("could not run yt-dlp (run `crabwave doctor`)")?;
        attempt.tree = tree::Tree::new(&child);
        // Drained as it comes, so a chatty yt-dlp can't block on a full pipe.
        let mut stderr = child.stderr.take().context("yt-dlp stderr")?;
        let stderr = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).trim().to_owned()
        });

        let Limits { stall, total } = self.limits;
        let started = Instant::now();
        let mut progress = (attempt.bytes(), started);
        let mut poll = tokio::time::interval((stall / 4).min(Duration::from_secs(1)));
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let status = loop {
            tokio::select! {
                status = child.wait() => break status.context("waiting for yt-dlp")?,
                _ = poll.tick() => {
                    let now = Instant::now();
                    let bytes = attempt.bytes();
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
                    // The tree first; yt-dlp itself too, in case there is no tree to
                    // kill (no Job Object on Windows), so the wait always returns.
                    attempt.tree.kill();
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    bail!("download stopped: {why}");
                }
            }
        };
        // yt-dlp is gone (and reaped): its process group id may be reused from now on.
        attempt.tree.release();
        if !status.success() {
            bail!("yt-dlp failed: {}", stderr.await.unwrap_or_default());
        }
        let file = attempt
            .finished(&stem)
            .context("yt-dlp finished but left no audio file")?;
        if let Some(path) = self.find(&track.id) {
            return Ok(path); // another download of the same track won the race
        }
        let name = file.file_name().context("downloaded file has no name")?;
        let path = self.dir.join(name);
        std::fs::rename(&file, &path).context("moving the download into the cache")?;
        Ok(path)
    }
}

/// One download attempt: its private directory under the cache (same filesystem, so the
/// final rename is atomic) and yt-dlp's process tree. Dropping it kills what still runs and
/// deletes whatever is left in the directory.
struct Attempt {
    dir: PathBuf,
    tree: tree::Tree,
}

impl Attempt {
    fn new(cache: &Path, stem: &str) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = cache.join(format!(".dl-{stem}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        Ok(Self {
            dir,
            tree: tree::Tree::none(),
        })
    }

    /// Bytes written so far, partial files included: progress without parsing yt-dlp's
    /// output.
    fn bytes(&self) -> u64 {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
    }

    fn finished(&self, stem: &str) -> Option<PathBuf> {
        std::fs::read_dir(&self.dir)
            .ok()?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .find(|p| is_finished(p, stem))
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.tree.kill();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `<stem>.<ext>` with a non-empty, plain alphanumeric extension.
fn is_finished(path: &Path, stem: &str) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|ext| !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// yt-dlp's whole process tree, so a kill also stops what it started (ffmpeg).
#[cfg(unix)]
mod tree {
    use tokio::process::{Child, Command};

    /// Runs the child in a new process group, led by itself.
    pub fn prepare(command: &mut Command) {
        command.process_group(0);
    }

    pub struct Tree {
        group: Option<libc::pid_t>,
    }

    impl Tree {
        pub fn none() -> Self {
            Self { group: None }
        }

        pub fn new(child: &Child) -> Self {
            Self {
                group: child.id().and_then(|id| libc::pid_t::try_from(id).ok()),
            }
        }

        /// SIGKILL to the group. Only while the leader is unreaped, so the id is still ours.
        pub fn kill(&mut self) {
            if let Some(group) = self.group.take() {
                // SAFETY: plain syscall; `group` is the unreaped child's own group.
                unsafe {
                    libc::killpg(group, libc::SIGKILL);
                }
            }
        }

        /// The leader exited: forget the group without killing.
        pub fn release(&mut self) {
            self.group = None;
        }
    }
}

/// yt-dlp's whole process tree: a Job Object that kills its processes when closed.
/// (Processes yt-dlp starts before it is assigned to the job escape it; yt-dlp only starts
/// ffmpeg much later.)
#[cfg(windows)]
mod tree {
    use std::ptr;

    use tokio::process::{Child, Command};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    pub fn prepare(_command: &mut Command) {}

    pub struct Tree {
        /// Null when there is no job (none yet, or creating it failed).
        job: HANDLE,
    }

    // SAFETY: a job handle is a process-wide kernel handle, usable from any thread.
    unsafe impl Send for Tree {}
    unsafe impl Sync for Tree {}

    impl Tree {
        pub fn none() -> Self {
            Self {
                job: ptr::null_mut(),
            }
        }

        /// Best effort: without a job, only yt-dlp itself is killed (`kill_on_drop`).
        pub fn new(child: &Child) -> Self {
            let Some(process) = child.raw_handle() else {
                return Self::none();
            };
            // SAFETY: documented Win32 calls with valid arguments; the handle is closed on
            // every path that doesn't keep it.
            unsafe {
                let job = CreateJobObjectW(ptr::null(), ptr::null());
                if job.is_null() {
                    return Self::none();
                }
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) != 0
                    && AssignProcessToJobObject(job, process as HANDLE) != 0;
                if !ok {
                    CloseHandle(job);
                    return Self::none();
                }
                Self { job }
            }
        }

        pub fn kill(&mut self) {
            if !self.job.is_null() {
                // SAFETY: `job` is our open job handle; closed exactly once.
                unsafe {
                    TerminateJobObject(self.job, 1);
                    CloseHandle(self.job);
                }
                self.job = ptr::null_mut();
            }
        }

        /// yt-dlp exited. Closing the job still ends anything it left running.
        pub fn release(&mut self) {
            if !self.job.is_null() {
                // SAFETY: as in `kill`.
                unsafe {
                    CloseHandle(self.job);
                }
                self.job = ptr::null_mut();
            }
        }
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
        // `$out` is inside the attempt's private directory.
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

    /// Files and directories left in the cache dir.
    #[cfg(unix)]
    fn cache_entries(cache: &Cache) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(cache.dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_tree_and_deletes_partial_files() {
        // Like yt-dlp running ffmpeg: a child process, plus fragment files, then a hang.
        let body = r#"sleep 30 &
echo $! > "$(dirname "$(dirname "$out")")/../grandchild.pid"
echo frag > "$out.part-Frag1"
wait"#;
        let (cache, dir) = fake_cache("tree", body, short_limits());
        let err = cache.download(&song()).await.unwrap_err();
        assert!(format!("{err:#}").contains("no progress"), "{err:#}");

        let pid: i32 = std::fs::read_to_string(dir.join("grandchild.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Killed, then reaped by init.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(pid), "yt-dlp's child {pid} survived the kill");
        assert!(
            cache_entries(&cache).is_empty(),
            "{:?}",
            cache_entries(&cache)
        );
        assert_eq!(cache.find(&song().id), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_download_kills_yt_dlp_and_cleans_up() {
        let body = r#"sleep 30 &
echo $! > "$(dirname "$(dirname "$out")")/../grandchild.pid"
echo frag > "$out.part"
wait"#;
        let (cache, dir) = fake_cache("drop", body, Limits::default());
        let track = song();
        let download = cache.download(&track);
        assert!(
            tokio::time::timeout(Duration::from_millis(500), download)
                .await
                .is_err()
        );
        let pid: i32 = std::fs::read_to_string(dir.join("grandchild.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(pid), "yt-dlp's child {pid} survived the drop");
        assert!(
            cache_entries(&cache).is_empty(),
            "{:?}",
            cache_entries(&cache)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn errors_do_not_carry_the_title() {
        let mut track = song();
        track.title = "evil\u{1b}[2Jtitle".into();
        let (cache, dir) = fake_cache("title", "exit 1", short_limits());
        let err = format!("{:#}", cache.download(&track).await.unwrap_err());
        assert!(!err.contains("evil"), "{err}");
        let (cache2, dir2) = fake_cache("title2", "exec sleep 30", short_limits());
        let err = format!("{:#}", cache2.download(&track).await.unwrap_err());
        assert!(!err.contains("evil"), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(dir2).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn downloads_still_succeed_and_fail_normally() {
        let body = r#"sleep 0.2; echo audio > "$out""#;
        let (cache, dir) = fake_cache("ok", body, short_limits());
        let path = cache.download(&song()).await.unwrap();
        assert_eq!(path, cache.dir().join("youtube_abc.webm"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "audio\n");
        // Only the finished file is left: the attempt's directory is gone.
        assert_eq!(cache_entries(&cache), ["youtube_abc.webm"]);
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
        for leftover in [
            "youtube_abc.webm.part",
            "youtube_abc.webm.part-Frag1",
            "youtube_abc.webm.ytdl",
            "youtube_abc.temp.webm",
            "youtube_abc.",
            "youtube_abcd.webm",
        ] {
            std::fs::write(dir.join(leftover), b"").unwrap();
        }
        std::fs::create_dir(dir.join("youtube_abc.dir")).unwrap();
        assert_eq!(cache.find(&id), None);
        std::fs::write(dir.join("youtube_abc.webm"), b"").unwrap();
        assert_eq!(cache.find(&id), Some(dir.join("youtube_abc.webm")));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
