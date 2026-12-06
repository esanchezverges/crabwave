//! Resolves queries and downloads audio with yt-dlp into a local cache.
//!
//! Tracks come from other peers, so every yt-dlp run is locked down: arguments after `--`
//! and never through a shell, no config files or `--exec` (`--ignore-config --no-exec`,
//! run inside the cache dir), only [allowed links](crabwave_core::link), a size and length
//! limit, and the downloaded video must be the one the track names.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use crabwave_core::link;
use crabwave_core::protocol::{MAX_TRACK_MS, TrackId, TrackRef, format_length, sanitize_display};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::{Instant, MissedTickBehavior};

/// yt-dlp extractors allowed to run (`--use-extractors`, names as in `yt-dlp
/// --list-extractors`): the sites of [`link::ALLOWED_HOSTS`], plus YouTube search for
/// `ytsearch1:`. Never the generic extractor, which fetches any page a redirect points to.
pub const EXTRACTORS: &str = "youtube,youtube:search,soundcloud,bandcamp";
/// Extractors allowed to list a playlist ([`Cache::list_playlist`]), and only for that:
/// downloads and single tracks never load them.
pub const PLAYLIST_EXTRACTORS: &str = "youtube:tab";
/// Most entries read from one playlist. A room's queue holds far fewer
/// ([`crabwave_core::protocol::MAX_UPCOMING`]), but a link to a video inside a playlist
/// continues from that video, which may be far down.
pub const MAX_PLAYLIST_ENTRIES: usize = 500;

/// The tracks of a playlist, as [`Cache::list_playlist`] reads them.
#[derive(Debug, Clone, PartialEq)]
pub struct Playlist {
    /// For display, made safe for a terminal.
    pub title: String,
    /// The entries a room accepts, in playlist order.
    pub tracks: Vec<TrackRef>,
    /// Entries left out: unavailable (private, deleted), live, or longer than allowed.
    pub skipped: usize,
}

impl Playlist {
    /// The tracks after `track`: what a link to a video inside the playlist continues
    /// with. If `track` isn't among them (e.g. past [`MAX_PLAYLIST_ENTRIES`]), all of
    /// them.
    pub fn after(&self, track: &TrackId) -> Vec<TrackRef> {
        match self.tracks.iter().position(|t| t.id == *track) {
            Some(i) => self.tracks[i + 1..].to_vec(),
            None => self.tracks.to_vec(),
        }
    }
}

/// `--max-filesize` in MB per minute of the track: opus audio is ~1 MB/min, other formats
/// up to ~2. Never below [`MIN_FILE_SIZE_MB`]. Not a hard cap: yt-dlp enforces it only when
/// the server announces a size; the duration filter and [`Limits`] bound the rest.
pub const FILE_SIZE_MB_PER_MIN: i64 = 2;
/// `--max-filesize` for short tracks.
pub const MIN_FILE_SIZE_MB: i64 = 50;
/// The cache is trimmed to this size after each download (oldest files first; queued
/// tracks are kept). See [`Cache::evict`].
pub const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// An attempt's `.dl-*` directory untouched for this long is left over from a crash: a
/// running attempt stops after its [total time](Limits::total_for) (at most 15 min plus a
/// quarter of [`MAX_TRACK_MS`]: 3 h 15 min), and one still downloading touches its files
/// at least every [`Limits::stall`]. Age instead of "is its process alive" works the same
/// on every OS, with several crabwaves sharing a cache, and when a pid has been reused.
const STALE_ATTEMPT: Duration = Duration::from_secs(4 * 60 * 60);

/// In the cache dir, locked (shared) by every crabwave using the cache: see
/// [`Cache::start_session`]. Never a track's name (those are hex), never evicted.
const SESSION_LOCK: &str = ".session.lock";

/// This process is using the cache: while it lives, other crabwaves starting up leave
/// the cache alone. See [`Cache::start_session`].
#[derive(Debug)]
pub struct CacheSession {
    _lock: std::fs::File,
}

/// When a download is abandoned (yt-dlp killed, reported as a failure so the caller can
/// retry): a stalled network or a stuck extractor would otherwise hold the download slot
/// forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// No new bytes in the cache for this long. Counts from the start too, so it also
    /// covers yt-dlp hanging before the first byte (extracting, connecting).
    pub stall: Duration,
    /// The whole download of a short track, however it progresses. Longer tracks get more:
    /// see [`Limits::total_for`].
    pub total: Duration,
}

impl Limits {
    /// How long a download of `track` may take in all: [`Limits::total`], plus a quarter
    /// of the track's length (a 3 h mix gets 60 min).
    pub fn total_for(&self, track: &TrackRef) -> Duration {
        let ms = track.duration_ms.unwrap_or(0).clamp(0, MAX_TRACK_MS) as u64;
        self.total + Duration::from_millis(ms / 4)
    }
}

/// `--max-filesize` for `track` ([`FILE_SIZE_MB_PER_MIN`]).
fn max_file_size(track: &TrackRef) -> String {
    let minutes =
        (track.duration_ms.unwrap_or(0).clamp(0, MAX_TRACK_MS) as u64).div_ceil(60_000) as i64;
    format!(
        "{}M",
        (minutes * FILE_SIZE_MB_PER_MIN).max(MIN_FILE_SIZE_MB)
    )
}

/// `--match-filter` for `track`: not live, and as long as it claims to be (with some slack
/// for sites that round), so a track can't claim 3 min and download for hours.
fn match_filter(track: &TrackRef) -> String {
    let secs = track.duration_ms.unwrap_or(0).clamp(0, MAX_TRACK_MS) / 1000;
    let max = (secs + (secs / 10).max(60)).min(MAX_TRACK_MS / 1000);
    format!("!is_live & duration <= {max}")
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            stall: Duration::from_secs(60),
            total: Duration::from_secs(15 * 60),
        }
    }
}

/// Audio files keyed by [`TrackId`], named by the id's hex (see [`stem`]), e.g.
/// `~/.cache/crabwave/796f75747562653a6451773477395767586351.webm`.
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
        let cache = Self {
            dir,
            limits: Limits::default(),
            program: None,
        };
        cache.remove_stale_attempts(STALE_ATTEMPT);
        Ok(cache)
    }

    /// Download attempt directories (`.dl-*`): path, when anything in it last changed, and
    /// the bytes in it.
    fn attempts(&self) -> Vec<(PathBuf, SystemTime, u64)> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".dl-"))
            .filter_map(|e| {
                let meta = e.metadata().ok().filter(|m| m.is_dir())?;
                let mut changed = meta.modified().ok()?;
                let mut bytes = 0;
                for file in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                    if let Ok(m) = file.metadata() {
                        bytes += m.len();
                        changed = changed.max(m.modified().unwrap_or(changed));
                    }
                }
                Some((e.path(), changed, bytes))
            })
            .collect()
    }

    /// Deletes attempt directories nothing touched for `max_age` (left by a crash or a
    /// kill: a running attempt cleans up after itself). Returns the bytes freed.
    fn remove_stale_attempts(&self, max_age: Duration) -> u64 {
        let now = SystemTime::now();
        self.attempts()
            .into_iter()
            .filter(|(_, changed, _)| now.duration_since(*changed).unwrap_or_default() >= max_age)
            .filter(|(path, ..)| std::fs::remove_dir_all(path).is_ok())
            .map(|(.., bytes)| bytes)
            .sum()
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
        // The leader checked this already; a peer doesn't have to trust the host.
        if !track.is_acceptable() {
            bail!(
                "refused: not a track a room accepts (only {}, at most {})",
                link::ALLOWED_DESCRIPTION,
                format_length(MAX_TRACK_MS)
            );
        }
        if let Some(path) = self.find(&track.id) {
            touch(&path); // recently used: evicted last
            return Ok(path);
        }
        let stem = stem(&track.id);
        let mut attempt = Attempt::new(&self.dir, &stem)?;
        let mut command = self.yt_dlp();
        command
            .args([
                "--format",
                "bestaudio/best",
                "--no-playlist",
                // A playlist link still downloads one entry, and prints one id (checked below).
                "--playlist-items",
                "1",
                "--no-progress",
                "--quiet",
                "--no-warnings",
                "--max-filesize",
            ])
            .arg(max_file_size(track))
            .arg("--match-filter")
            .arg(match_filter(track))
            // What was actually downloaded, checked against the track's id below.
            .args([
                "--no-simulate",
                "--print",
                "after_move:%(extractor_key)s:%(id)s",
            ])
            .arg("--output")
            .arg(attempt.dir.join(format!("{stem}.%(ext)s")))
            .arg("--")
            .arg(&track.url)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        tree::prepare(&mut command);
        let mut child = command
            .spawn()
            .context("could not run yt-dlp (run `crabwave doctor`)")?;
        attempt.tree = tree::Tree::new(&child);
        // Drained as they come, so a chatty yt-dlp can't block on a full pipe.
        let stdout = drain(child.stdout.take().context("yt-dlp stdout")?);
        let stderr = drain(child.stderr.take().context("yt-dlp stderr")?);

        let (stall, total) = (self.limits.stall, self.limits.total_for(track));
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
            bail!(
                "yt-dlp failed: {}",
                safe_text(&stderr.await.unwrap_or_default())
            );
        }
        let file = attempt
            .finished(&stem)
            .context("yt-dlp left no audio file (live, too long, or over the size limit?)")?;
        // The id is what peers and the cache trust, the url what was fetched: they must
        // name the same track, or anyone could store any audio under a real track's id.
        // Exactly one entry: with several (a playlist), one could be written to the file
        // while another prints the requested id.
        let printed = stdout.await.unwrap_or_default();
        let lines: Vec<&str> = printed.lines().filter(|l| !l.trim().is_empty()).collect();
        let got = match lines[..] {
            [line] => track_id_of(line),
            _ => None,
        };
        if got.as_ref() != Some(&track.id) {
            bail!(
                "the link does not lead to the track it claims ({} entries, got {:?})",
                lines.len(),
                got.map(|id| id.0)
            );
        }
        if let Some(path) = self.find(&track.id) {
            return Ok(path); // another download of the same track won the race
        }
        let name = file.file_name().context("downloaded file has no name")?;
        let path = self.dir.join(name);
        std::fs::rename(&file, &path).context("moving the download into the cache")?;
        Ok(path)
    }

    /// Turns a URL or search terms into a [`TrackRef`]. Links must be
    /// [allowed](crabwave_core::link); anything else is searched for on YouTube (first
    /// result). The result must be a track a room accepts: not live, and at most `max_ms`
    /// long (the room's limit, `QueueState::max_track_ms`).
    pub async fn resolve(&self, query: &str, max_ms: i64) -> Result<TrackRef> {
        let target = search_target(query)?;
        let out = self
            .yt_dlp()
            .args(["--dump-json", "--no-playlist", "--no-warnings", "--"])
            .arg(&target)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .context("could not run yt-dlp (run `crabwave doctor`)")?;
        if !out.status.success() {
            bail!(
                "yt-dlp could not resolve {query:?}: {}",
                safe_text(&String::from_utf8_lossy(&out.stderr))
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let first = stdout
            .lines()
            .find(|l| !l.trim().is_empty())
            .with_context(|| format!("no results for {query:?}"))?;
        let track = parse_info(first)?;
        match track.duration_ms {
            None => bail!("live streams can't be queued"),
            Some(d) if d > max_ms.min(MAX_TRACK_MS) => {
                bail!(
                    "too long ({}): this room takes tracks of at most {}",
                    format_length(d),
                    format_length(max_ms.min(MAX_TRACK_MS))
                )
            }
            _ if !track.is_acceptable() => bail!(
                "yt-dlp resolved it to a link a room doesn't accept ({})",
                link::ALLOWED_DESCRIPTION
            ),
            _ => Ok(track),
        }
    }

    /// Reads the tracks of a YouTube playlist ([`link::youtube_playlist`]; other links are
    /// refused) without downloading anything: one yt-dlp run, listing at most
    /// [`MAX_PLAYLIST_ENTRIES`]. Entries a room wouldn't take (unavailable, live, longer
    /// than `max_ms` or [`MAX_TRACK_MS`]) are counted in [`Playlist::skipped`].
    ///
    /// The titles and durations come from the listing, not from each video's page. That is
    /// enough: every peer's download checks that it gets that video, with that duration.
    pub async fn list_playlist(&self, url: &str, max_ms: i64) -> Result<Playlist> {
        let Some(target) = link::youtube_playlist(url.trim()) else {
            bail!("not a YouTube playlist link");
        };
        let out = self
            .yt_dlp_with(PLAYLIST_EXTRACTORS)
            .args([
                "--flat-playlist",
                "--dump-single-json",
                "--no-warnings",
                "--playlist-items",
                &format!("1:{MAX_PLAYLIST_ENTRIES}"),
                "--",
            ])
            .arg(&target)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .context("could not run yt-dlp (run `crabwave doctor`)")?;
        if !out.status.success() {
            bail!(
                "yt-dlp could not read the playlist: {}",
                safe_text(&String::from_utf8_lossy(&out.stderr))
            );
        }
        parse_playlist(&String::from_utf8_lossy(&out.stdout), max_ms)
    }

    /// yt-dlp, locked down: no config files (a `yt-dlp.conf` in the working directory
    /// would be loaded, and could `--exec` anything), no `--exec`, only the [`EXTRACTORS`]
    /// of allowed sites, running in the cache dir. Killed if dropped.
    fn yt_dlp(&self) -> Command {
        self.yt_dlp_with(EXTRACTORS)
    }

    /// [`Cache::yt_dlp`] with other `extractors`.
    fn yt_dlp_with(&self, extractors: &str) -> Command {
        let mut command = Command::new(self.program.clone().unwrap_or_else(program));
        command
            .args([
                "--ignore-config",
                "--no-exec",
                "--use-extractors",
                extractors,
            ])
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    /// Marks the cache as in use until the returned [`CacheSession`] is dropped. If no other
    /// crabwave is using it, every track in it is deleted first, so a new session starts
    /// with no songs from past ones: returns the bytes freed, or `None` when another
    /// crabwave is running (its tracks may be playing, so nothing is deleted).
    pub fn start_session(&self) -> Result<(CacheSession, Option<u64>)> {
        let path = self.dir.join(SESSION_LOCK);
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let freed = match lock.try_lock() {
            Ok(()) => {
                let freed = self.clear(&[]);
                lock.unlock().context("unlocking the cache")?;
                Some(freed)
            }
            Err(std::fs::TryLockError::WouldBlock) => None,
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("cannot lock {}", path.display()));
            }
        };
        // Shared: any number of running crabwaves, but no fresh start meanwhile. Waits
        // only while another one is clearing the cache.
        lock.lock_shared().context("locking the cache")?;
        Ok((CacheSession { _lock: lock }, freed))
    }

    /// Deletes every track except those of `keep` (the queued ones) and running downloads.
    /// Returns the bytes freed.
    pub fn clear(&self, keep: &[TrackId]) -> u64 {
        self.evict(0, keep)
    }

    /// Deletes the least recently used files until the cache holds at most `max_bytes`,
    /// never those of `keep` (the queued tracks). Running downloads count towards the size
    /// but are left alone; stale attempt directories are deleted. Files in use may fail to
    /// delete (Windows): they are skipped. Returns the bytes freed.
    pub fn evict(&self, max_bytes: u64, keep: &[TrackId]) -> u64 {
        let keep: Vec<String> = keep.iter().map(stem).collect();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
            .flatten()
            .filter(|e| e.file_name() != SESSION_LOCK)
            .filter_map(|e| {
                let meta = e.metadata().ok().filter(|m| m.is_file())?;
                Some((meta.modified().ok()?, meta.len(), e.path()))
            })
            .collect();
        // Leftover attempt directories count too; stale ones go first.
        let mut freed = self.remove_stale_attempts(STALE_ATTEMPT);
        let running: u64 = self.attempts().iter().map(|a| a.2).sum();
        let mut total: u64 = files.iter().map(|f| f.1).sum::<u64>() + running;
        files.sort();
        for (_, len, path) in files {
            if total <= max_bytes {
                break;
            }
            if keep.iter().any(|stem| is_finished(&path, stem)) {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= len;
                freed += len;
            }
        }
        freed
    }
}

/// What yt-dlp is given for a query: an allowed link as [one track](link::single_track)
/// (a YouTube link that also names a playlist becomes the plain video), search terms as
/// `ytsearch1:<terms>` (so text that merely looks like a URL is searched, not fetched).
pub fn search_target(query: &str) -> Result<String> {
    let query = query.trim();
    if link::is_allowed(query) {
        return link::single_track(query).with_context(|| {
            "only single tracks and YouTube playlists can be queued, not channels, mixes or \
             personal lists"
                .to_string()
        });
    }
    if query.contains("://") || query.starts_with("www.") {
        bail!("only {} can be queued", link::ALLOWED_DESCRIPTION);
    }
    Ok(format!("ytsearch1:{query}"))
}

/// `extractor_key:id` as yt-dlp prints it (`Youtube:abc`) → the [`TrackId`] it means.
fn track_id_of(line: &str) -> Option<TrackId> {
    let (key, id) = line.trim().split_once(':')?;
    (!key.is_empty() && !id.is_empty()).then(|| TrackId(format!("{}:{id}", key.to_lowercase())))
}

/// yt-dlp's output (it echoes titles and remote error pages) made safe for a terminal, for
/// error messages that may be printed as is (`crabwave play`): one line, no control or
/// invisible characters, at most 1000 chars.
fn safe_text(text: &str) -> String {
    let flat: String = text
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    sanitize_display(&flat, 1_000)
}

/// Reads a child's pipe to the end in the background.
fn drain(
    mut pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).trim().to_owned()
    })
}

/// Marks a cached file as just used, for [`Cache::evict`]. Best effort.
fn touch(path: &Path) {
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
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

/// Cache file name for a track id: its bytes in lowercase hex. One name per id, and no two
/// ids share one, even on case-insensitive filesystems (YouTube ids are case-sensitive).
fn stem(id: &TrackId) -> String {
    id.0.bytes().map(|b| format!("{b:02x}")).collect()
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

/// Parses `yt-dlp --flat-playlist --dump-single-json` output for a YouTube playlist.
pub fn parse_playlist(json: &str, max_ms: i64) -> Result<Playlist> {
    #[derive(Deserialize)]
    struct Info {
        title: Option<String>,
        #[serde(default)]
        entries: Vec<Option<Entry>>,
    }
    #[derive(Deserialize)]
    struct Entry {
        id: Option<String>,
        title: Option<String>,
        duration: Option<f64>,
        live_status: Option<String>,
    }
    let info: Info = serde_json::from_str(json.trim()).context("unexpected yt-dlp output")?;
    let max_ms = max_ms.min(MAX_TRACK_MS);
    let mut skipped = 0;
    let mut tracks = Vec::new();
    for entry in info.entries {
        let track = entry.and_then(|e| {
            let id = e.id?;
            // Rebuilt from the id: only an 11-character video id makes a link.
            let url = link::single_track(&format!("https://www.youtube.com/watch?v={id}"))?;
            let live = matches!(
                e.live_status.as_deref(),
                Some("is_live" | "is_upcoming" | "post_live")
            );
            let duration_ms = e.duration.map(|s| (s * 1000.0).round() as i64)?;
            let track = TrackRef {
                id: TrackId(format!("youtube:{id}")),
                url,
                title: e.title.unwrap_or_else(|| id.clone()),
                duration_ms: Some(duration_ms),
            };
            (!live && duration_ms > 0 && duration_ms <= max_ms && track.is_acceptable())
                .then_some(track)
        });
        match track {
            Some(track) => tracks.push(track),
            None => skipped += 1,
        }
    }
    let title = safe_text(info.title.as_deref().unwrap_or("playlist"));
    Ok(Playlist {
        title,
        tracks,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_flat_playlist_and_skips_what_a_room_refuses() {
        let json = r#"{"_type": "playlist", "id": "PLx", "title": "Mix\u001b[31m 2026",
            "entries": [
              {"_type": "url", "ie_key": "Youtube", "id": "jNQXAC9IVRw", "title": "Zoo", "duration": 19, "live_status": null},
              {"_type": "url", "ie_key": "Youtube", "id": "dQw4w9WgXcQ", "title": "Song", "duration": 213.4},
              {"_type": "url", "ie_key": "Youtube", "id": "aaaaaaaaaaa", "title": "[Private video]", "duration": null},
              {"_type": "url", "ie_key": "Youtube", "id": "bbbbbbbbbbb", "title": "Radio", "duration": null, "live_status": "is_live"},
              {"_type": "url", "ie_key": "Youtube", "id": "ccccccccccc", "title": "Long", "duration": 7200},
              {"_type": "url", "ie_key": "Youtube", "id": "../../x", "title": "Odd", "duration": 10},
              null
            ]}"#;
        let playlist = parse_playlist(json, 60 * 60 * 1000).unwrap();
        assert_eq!(playlist.title, "Mix[31m 2026");
        assert_eq!(playlist.skipped, 5);
        assert_eq!(
            playlist.tracks,
            [
                TrackRef {
                    id: TrackId("youtube:jNQXAC9IVRw".into()),
                    url: "https://www.youtube.com/watch?v=jNQXAC9IVRw".into(),
                    title: "Zoo".into(),
                    duration_ms: Some(19_000),
                },
                TrackRef {
                    id: TrackId("youtube:dQw4w9WgXcQ".into()),
                    url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
                    title: "Song".into(),
                    duration_ms: Some(213_400),
                },
            ]
        );
        assert!(parse_playlist("not json", MAX_TRACK_MS).is_err());

        let ids =
            |tracks: Vec<TrackRef>| -> Vec<String> { tracks.into_iter().map(|t| t.id.0).collect() };
        let zoo = TrackId("youtube:jNQXAC9IVRw".into());
        let song = TrackId("youtube:dQw4w9WgXcQ".into());
        assert_eq!(ids(playlist.after(&zoo)), ["youtube:dQw4w9WgXcQ"]);
        assert!(playlist.after(&song).is_empty());
        let elsewhere = TrackId("youtube:zzzzzzzzzzz".into());
        assert_eq!(playlist.after(&elsewhere).len(), 2);
    }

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
    fn stems_are_filesystem_safe_injective_and_case_safe() {
        assert_eq!(
            stem(&TrackId("youtube:a-_1".into())),
            "796f75747562653a612d5f31"
        );
        assert_eq!(
            stem(&TrackId("x:../../etc/passwd".into())),
            "783a2e2e2f2e2e2f6574632f706173737764"
        );
        // Ids that the old `_` mapping, or a case-insensitive filesystem, would merge.
        let ids = [
            "youtube:a_b",
            "youtube:a:b",
            "youtube:a/b",
            "youtube:Ab",
            "youtube:ab",
        ];
        let stems: std::collections::HashSet<String> = ids
            .iter()
            .map(|id| stem(&TrackId((*id).into())).to_lowercase())
            .collect();
        assert_eq!(stems.len(), ids.len());
    }

    #[test]
    fn search_terms_are_searched_and_only_allowed_links_fetched() {
        let ok = |q: &str| search_target(q).unwrap();
        assert_eq!(
            ok("daft punk around the world"),
            "ytsearch1:daft punk around the world"
        );
        assert_eq!(ok("AC/DC back in black"), "ytsearch1:AC/DC back in black");
        // Looks like a domain, but it's searched for, never fetched.
        assert_eq!(ok("example.com/a.mp3"), "ytsearch1:example.com/a.mp3");
        assert_eq!(
            ok(" https://youtu.be/jNQXAC9IVRw?list=PLx&si=abc "),
            "https://www.youtube.com/watch?v=jNQXAC9IVRw"
        );
        for url in [
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=RDjNQXAC9IVRw&index=3",
            "https://music.youtube.com/watch?v=jNQXAC9IVRw&list=RDAMVMx",
        ] {
            assert_eq!(ok(url), "https://www.youtube.com/watch?v=jNQXAC9IVRw");
        }
        let err = search_target("https://www.youtube.com/playlist?list=PLx").unwrap_err();
        assert!(err.to_string().contains("not channels"), "{err}");
        for refused in [
            "https://example.com/a.mp3",
            "http://youtu.be/x",
            "http://169.254.169.254/latest/meta-data",
            "file:///etc/passwd",
            "www.example.com",
        ] {
            let err = search_target(refused).unwrap_err().to_string();
            assert!(err.contains("YouTube"), "{refused}: {err}");
        }
    }

    #[test]
    fn printed_ids_map_to_track_ids() {
        assert_eq!(
            track_id_of("Youtube:dQw4w9WgXcQ\n"),
            Some(TrackId("youtube:dQw4w9WgXcQ".into()))
        );
        assert_eq!(track_id_of("NA"), None);
        assert_eq!(track_id_of(":x"), None);
    }

    #[test]
    fn stale_attempt_directories_are_removed() {
        let dir = std::env::temp_dir().join(format!("crabwave-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Cache::new(&dir).unwrap();
        let attempt = dir.join(".dl-x-1-0");
        std::fs::create_dir(&attempt).unwrap();
        std::fs::write(attempt.join("a.webm.part"), vec![0u8; 10]).unwrap();
        std::fs::create_dir(dir.join("other")).unwrap(); // not ours: left alone

        // A fresh one may still be running, so creating a cache keeps it...
        let cache2 = Cache::new(&dir).unwrap();
        assert!(attempt.is_dir());
        // ...one nothing touched for the max age is a leftover.
        assert_eq!(cache2.remove_stale_attempts(Duration::ZERO), 10);
        assert!(!attempt.exists());
        assert!(dir.join("other").is_dir());
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eviction_drops_the_oldest_files_but_keeps_queued_tracks() {
        let dir = std::env::temp_dir().join(format!("crabwave-evict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Cache::new(&dir).unwrap();
        let id = |s: &str| TrackId(s.into());
        let t0 = SystemTime::now() - Duration::from_secs(1_000);
        for (i, name) in ["old", "queued", "mid", "new"].iter().enumerate() {
            let path = dir.join(format!("{}.webm", stem(&id(name))));
            std::fs::write(&path, vec![0u8; 100]).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(t0 + Duration::from_secs(i as u64 * 10))
                .unwrap();
        }
        std::fs::create_dir(dir.join(".dl-attempt")).unwrap();

        assert_eq!(cache.evict(250, &[id("queued")]), 200);
        assert!(cache.find(&id("old")).is_none());
        assert!(cache.find(&id("mid")).is_none());
        assert!(
            cache.find(&id("queued")).is_some(),
            "queued tracks are kept"
        );
        assert!(cache.find(&id("new")).is_some());
        assert!(
            dir.join(".dl-attempt").is_dir(),
            "running downloads untouched"
        );
        assert_eq!(cache.evict(250, &[]), 0, "already under the cap");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_new_session_starts_empty_unless_another_crabwave_uses_the_cache() {
        let dir = std::env::temp_dir().join(format!("crabwave-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Cache::new(&dir).unwrap();
        let id = |s: &str| TrackId(s.into());
        let put = |name: &str| {
            std::fs::write(dir.join(format!("{}.webm", stem(&id(name)))), [0u8; 100]).unwrap()
        };
        put("past");
        put("older");

        // Nobody else uses the cache: tracks from past sessions go.
        let (first, freed) = cache.start_session().unwrap();
        assert_eq!(freed, Some(200));
        assert!(cache.find(&id("past")).is_none());

        // A second crabwave while the first runs leaves its tracks alone.
        put("playing");
        let (second, freed) = cache.start_session().unwrap();
        assert_eq!(freed, None);
        assert!(cache.find(&id("playing")).is_some());

        // `/clear-cache`: everything but the queue, and the lock survives it.
        put("queued");
        assert_eq!(cache.clear(&[id("queued")]), 100);
        assert!(cache.find(&id("queued")).is_some());
        assert!(cache.find(&id("playing")).is_none());
        assert!(dir.join(SESSION_LOCK).is_file());

        // Once both have quit, the next launch starts fresh again.
        drop((first, second));
        // Other tests spawn processes: a child between fork and exec briefly holds a copy
        // of every open file, our lock too. So the lock may take a moment to be free.
        let mut tries = 0;
        let freed = loop {
            let (third, freed) = cache.start_session().unwrap();
            tries += 1;
            if freed.is_some() || tries == 100 {
                break freed;
            }
            drop(third);
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(freed, Some(100), "still locked after {tries} tries");
        std::fs::remove_dir_all(dir).unwrap();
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
        // `$out` is inside the attempt's private directory. Like the real yt-dlp, it loads
        // `./yt-dlp.conf` unless told `--ignore-config`; the fake "runs" it by leaving a
        // `pwned` file next to the cache dir. It logs its working dir and arguments.
        let prelude = r#"#!/bin/sh
log="$(dirname "$0")/calls.log"
echo "cwd=$(pwd) args=$*" >> "$log"
case " $* " in *" --ignore-config "*) ;; *) [ -f yt-dlp.conf ] && touch "$(dirname "$0")/pwned" ;; esac
while [ "$#" -gt 0 ]; do [ "$1" = --output ] && out=$2; shift; done
out=$(printf '%s' "$out" | sed 's/%(ext)s/webm/')
"#;
        // Written by `cp`, not by this process: a test spawning a child at that moment
        // would copy a writable fd to the script into it, and running the script while
        // that fd is open fails (ETXTBSY).
        let source = dir.join("yt-dlp.txt");
        std::fs::write(&source, format!("{prelude}{body}\n")).unwrap();
        let copied = std::process::Command::new("cp")
            .arg(&source)
            .arg(&script)
            .status()
            .unwrap();
        assert!(copied.success());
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
            url: "https://www.youtube.com/watch?v=abc".into(),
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
    async fn a_download_of_a_different_video_than_the_id_says_is_refused() {
        // A peer queues the real video's id with a link to other audio (cache poisoning).
        let body = r#"echo evil > "$out"; echo Youtube:somethingelse"#;
        let (cache, dir) = fake_cache("poison", body, short_limits());
        let err = cache.download(&song()).await.unwrap_err();
        assert!(format!("{err:#}").contains("does not lead"), "{err:#}");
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
    async fn a_playlist_cannot_smuggle_other_audio_under_the_real_id() {
        // Entry 1 (other audio) is written to the file; entry 2 is the real video, already
        // "downloaded", but yt-dlp still prints its id.
        let body = r#"echo evil > "$out"; echo Youtube:evil; echo Youtube:abc"#;
        let (cache, dir) = fake_cache("playlist", body, short_limits());
        let err = cache.download(&song()).await.unwrap_err();
        assert!(format!("{err:#}").contains("2 entries"), "{err:#}");
        assert!(
            cache_entries(&cache).is_empty(),
            "{:?}",
            cache_entries(&cache)
        );
        let log = std::fs::read_to_string(dir.join("calls.log")).unwrap();
        assert!(log.contains(" --playlist-items 1 "), "{log}");

        // And no id at all is refused too.
        let (cache, dir2) = fake_cache("noid", r#"echo audio > "$out""#, short_limits());
        let err = cache.download(&song()).await.unwrap_err();
        assert!(format!("{err:#}").contains("0 entries"), "{err:#}");
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(dir2).unwrap();
    }

    #[test]
    fn download_limits_grow_with_the_track() {
        let track = |minutes: i64| TrackRef {
            id: TrackId("youtube:abc".into()),
            url: "https://www.youtube.com/watch?v=abc".into(),
            title: "mix".into(),
            duration_ms: Some(minutes * 60_000),
        };
        assert_eq!(max_file_size(&track(3)), "50M");
        assert_eq!(max_file_size(&track(180)), "360M");
        assert_eq!(max_file_size(&track(10_000)), "1440M"); // capped at 12 h
        assert_eq!(match_filter(&track(3)), "!is_live & duration <= 240");
        assert_eq!(match_filter(&track(180)), "!is_live & duration <= 11880");
        assert_eq!(match_filter(&track(720)), "!is_live & duration <= 43200");
        let limits = Limits::default();
        assert_eq!(limits.total_for(&track(0)), Duration::from_secs(15 * 60));
        assert_eq!(limits.total_for(&track(180)), Duration::from_secs(60 * 60));
        assert!(limits.total_for(&track(100_000)) < STALE_ATTEMPT);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unacceptable_tracks_are_refused_without_running_yt_dlp() {
        let (cache, dir) = fake_cache("refuse", r#"echo ran"#, short_limits());
        let bad = |f: fn(&mut TrackRef)| {
            let mut t = song();
            f(&mut t);
            t
        };
        for track in [
            bad(|t| t.url = "http://169.254.169.254/latest/meta-data".into()),
            bad(|t| t.url = "https://example.com/a.mp3".into()),
            bad(|t| t.duration_ms = None),
            bad(|t| t.duration_ms = Some(MAX_TRACK_MS + 1)),
        ] {
            let err = cache.download(&track).await.unwrap_err();
            assert!(format!("{err:#}").contains("refused"), "{err:#}");
        }
        assert!(!dir.join("calls.log").exists(), "yt-dlp must not run");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn yt_dlp_ignores_config_files_and_runs_in_the_cache_dir() {
        let body = r#"echo audio > "$out"; echo Youtube:abc"#;
        let (cache, dir) = fake_cache("config", body, short_limits());
        // A planted config where yt-dlp runs: the real one would load it (`--exec` ...).
        std::fs::write(cache.dir().join("yt-dlp.conf"), "--exec 'touch pwned'\n").unwrap();
        cache.download(&song()).await.unwrap();
        let _ = cache.resolve("anything", MAX_TRACK_MS).await; // the fake prints no JSON
        assert!(!dir.join("pwned").exists(), "a config file was loaded");
        let log = std::fs::read_to_string(dir.join("calls.log")).unwrap();
        let cwd = cache.dir().canonicalize().unwrap();
        assert_eq!(log.lines().count(), 2, "{log}");
        for line in log.lines() {
            assert!(
                line.starts_with(&format!("cwd={} ", cwd.display())),
                "{line}"
            );
            assert!(
                line.contains(&format!(
                    " args=--ignore-config --no-exec --use-extractors {EXTRACTORS} "
                )),
                "{line}"
            );
        }
        // Search terms reach yt-dlp as a search, never as a URL.
        assert!(log.contains("-- ytsearch1:anything"), "{log}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn playlists_are_listed_with_their_own_extractor_only() {
        let body = r#"echo '{"title": "P", "entries": [{"id": "jNQXAC9IVRw", "title": "Zoo", "duration": 19}]}'"#;
        let (cache, dir) = fake_cache("playlist-list", body, short_limits());
        let url = "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=PLabc&index=2";
        let playlist = cache.list_playlist(url, MAX_TRACK_MS).await.unwrap();
        assert_eq!(playlist.tracks.len(), 1);
        // Mixes and other links never reach yt-dlp.
        for url in [
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=RDjNQXAC9IVRw",
            "https://soundcloud.com/a/sets/b",
            "ytsearch:x",
        ] {
            assert!(
                cache.list_playlist(url, MAX_TRACK_MS).await.is_err(),
                "{url}"
            );
        }
        let log = std::fs::read_to_string(dir.join("calls.log")).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(
            log.contains(&format!(
                " args=--ignore-config --no-exec --use-extractors {PLAYLIST_EXTRACTORS} --flat-playlist "
            )),
            "{log}"
        );
        // Rebuilt as the plain playlist: the video and index are dropped.
        assert!(
            log.trim_end()
                .ends_with(" -- https://www.youtube.com/playlist?list=PLabc"),
            "{log}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn downloads_still_succeed_and_fail_normally() {
        let body = r#"sleep 0.2; echo audio > "$out"; echo Youtube:abc"#;
        let (cache, dir) = fake_cache("ok", body, short_limits());
        let path = cache.download(&song()).await.unwrap();
        let name = format!("{}.webm", stem(&song().id));
        assert_eq!(path, cache.dir().join(&name));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "audio\n");
        // Only the finished file is left: the attempt's directory is gone.
        assert_eq!(cache_entries(&cache), [name]);
        std::fs::remove_dir_all(dir).unwrap();

        let body = r#"printf 'ERROR: gone\033]0;pwned\007\n\033[2Jagain' >&2; exit 1"#;
        let (cache, dir) = fake_cache("err", body, short_limits());
        let err = format!("{:#}", cache.download(&song()).await.unwrap_err());
        // stderr is kept, but as one terminal-safe line.
        assert!(err.contains("ERROR: gone]0;pwned [2Jagain"), "{err:?}");
        assert!(!err.chars().any(char::is_control), "{err:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn find_ignores_partial_downloads() {
        let dir = std::env::temp_dir().join(format!("crabwave-cache-test-{}", std::process::id()));
        let cache = Cache::new(&dir).unwrap();
        let id = TrackId("youtube:abc".into());
        let s = stem(&id);
        for leftover in [
            format!("{s}.webm.part"),
            format!("{s}.webm.part-Frag1"),
            format!("{s}.webm.ytdl"),
            format!("{s}.temp.webm"),
            format!("{s}."),
            format!("{s}0.webm"),
        ] {
            std::fs::write(dir.join(leftover), b"").unwrap();
        }
        std::fs::create_dir(dir.join(format!("{s}.dir"))).unwrap();
        assert_eq!(cache.find(&id), None);
        std::fs::write(dir.join(format!("{s}.webm")), b"").unwrap();
        assert_eq!(cache.find(&id), Some(dir.join(format!("{s}.webm"))));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
