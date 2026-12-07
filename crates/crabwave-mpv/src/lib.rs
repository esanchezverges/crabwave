//! Drives an mpv process over its JSON IPC channel: an inherited socket pair on Unix, or a
//! randomly named pipe on Windows (see the `ipc` module).
//!
//! One `Mpv` owns one child process started with `--idle`, so it stays alive
//! between tracks. Commands are matched to replies by `request_id`; unsolicited
//! events (like `end-file`) arrive on the channel returned by [`Mpv::spawn`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use crabwave_core::player::PlayerCmd;
use crabwave_core::protocol::TrackId;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, WriteHalf,
};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

/// Default for [`Mpv::set_reply_timeout`].
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest IPC line read from mpv; longer ones are skipped. Replies and events used here
/// are tiny, so this only bounds memory.
const MAX_IPC_LINE: usize = 64 * 1024;

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Value>>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpvEvent {
    /// A file stopped playing. `reason` is mpv's: "eof", "stop", "quit", "error", "redirect".
    EndFile {
        reason: String,
    },
    Other(String),
}

/// mpv took longer than the reply timeout to answer a command. It is usually busy rather
/// than gone (e.g. its main thread is waiting for an audio device to wake up after a long
/// pause), so callers can keep going: the command was sent and mpv will still run it. A dead
/// mpv shows up as a closed IPC connection and an ended event channel instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeout;

impl std::fmt::Display for Timeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("mpv did not reply in time")
    }
}

impl std::error::Error for Timeout {}

/// Whether `error` (from any [`Mpv`] method) is a [`Timeout`].
pub fn is_timeout(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.is::<Timeout>())
}

pub struct Mpv {
    child: Child,
    writer: Mutex<WriteHalf<ipc::Stream>>,
    pending: Pending,
    next_id: AtomicU64,
    reply_timeout: Duration,
    /// mpv older than 0.38: `loadfile` takes no playlist index (see [`Mpv::load`]).
    old_loadfile: AtomicBool,
}

impl Mpv {
    /// Starts a private mpv instance. Pass `["--ao=null"]` in `extra_args` for silent tests.
    pub async fn spawn(extra_args: &[&str]) -> Result<(Self, mpsc::UnboundedReceiver<MpvEvent>)> {
        let mut command = Command::new(program());
        command
            .args(["--idle=yes", "--no-video", "--no-terminal", "--no-config"])
            // Own entry in the system volume mixer, so per-app settings saved for the
            // user's regular mpv (volume, balance) don't apply to crabwave.
            .arg("--audio-client-name=crabwave")
            // Speed nudges (see `set_speed`) resample instead of time-stretching: a 0.5 %
            // pitch change is inaudible, while the time-stretch filter smears the sound.
            .arg("--audio-pitch-correction=no")
            // Files come from other peers' links: play them as media only. No yt-dlp hook,
            // no references to other files/URLs (EDL, playlists, .cue, ...).
            .args([
                "--ytdl=no",
                "--access-references=no",
                "--load-unsafe-playlists=no",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let endpoint = ipc::Endpoint::prepare(&mut command)?;
        command.args(extra_args);
        let mut child = command
            .spawn()
            .context("could not start mpv (run `crabwave doctor`)")?;

        let stream = endpoint.connect(&mut child).await?;
        let (read, write) = tokio::io::split(stream);
        let pending = Pending::default();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        tokio::spawn(read_loop(read, pending.clone(), events_tx));

        let mpv = Self {
            child,
            writer: Mutex::new(write),
            pending,
            next_id: AtomicU64::new(1),
            reply_timeout: REPLY_TIMEOUT,
            old_loadfile: AtomicBool::new(false),
        };
        Ok((mpv, events_rx))
    }

    /// How long to wait for each reply before failing with [`Timeout`].
    pub fn set_reply_timeout(&mut self, timeout: Duration) {
        self.reply_timeout = timeout;
    }

    /// The mpv process id, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Sends a raw IPC command, e.g. `json!(["get_property", "volume"])`, and returns its `data`.
    pub async fn command(&self, args: Value) -> Result<Value> {
        self.raw(args).await?.map_err(|e| anyhow!("mpv: {e}"))
    }

    /// Outer error: IPC broken. Inner error: mpv rejected the command.
    async fn raw(&self, args: Value) -> Result<Result<Value, String>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);

        let mut line = serde_json::to_vec(&json!({ "command": args, "request_id": id }))?;
        line.push(b'\n');
        self.writer
            .lock()
            .await
            .write_all(&line)
            .await
            .context("mpv IPC write failed")?;

        let Ok(reply) = tokio::time::timeout(self.reply_timeout, rx).await else {
            // Nobody waits for this reply any more: drop it when (if) it arrives.
            self.pending.lock().unwrap().remove(&id);
            return Err(Timeout.into());
        };
        let reply = reply.map_err(|_| anyhow!("mpv closed the IPC connection"))?;
        Ok(match reply.get("error").and_then(Value::as_str) {
            Some("success") => Ok(reply.get("data").cloned().unwrap_or(Value::Null)),
            other => Err(other.unwrap_or("malformed reply").to_owned()),
        })
    }

    pub async fn load(&self, path: &Path, position_ms: i64, paused: bool) -> Result<()> {
        let path = path.to_str().context("track path is not valid UTF-8")?;
        let options = format!(
            "start={},pause={}",
            secs(position_ms),
            if paused { "yes" } else { "no" }
        );
        // mpv >= 0.38: loadfile <url> <flags> <index> <options>. Older mpv (e.g. 0.37 in
        // Ubuntu 24.04) has no <index> and rejects it as an invalid parameter: retry, and
        // remember, the old form `loadfile <url> <flags> <options>`.
        if !self.old_loadfile.load(Ordering::Relaxed) {
            match self
                .raw(json!(["loadfile", path, "replace", -1, &options]))
                .await?
            {
                Ok(_) => return Ok(()),
                Err(e) if e == "invalid parameter" => {
                    self.old_loadfile.store(true, Ordering::Relaxed)
                }
                Err(e) => return Err(anyhow!("mpv: {e}")),
            }
        }
        self.command(json!(["loadfile", path, "replace", options]))
            .await
            .map(drop)
    }

    pub async fn seek(&self, position_ms: i64) -> Result<()> {
        self.command(json!(["seek", secs(position_ms), "absolute+exact"]))
            .await
            .map(drop)
    }

    /// mpv's own volume, 0 to 100 (higher values are clamped: above 100 mpv amplifies,
    /// which distorts). Only loudness changes, not timing. Kept across tracks.
    pub async fn set_volume(&self, percent: u8) -> Result<()> {
        self.command(json!(["set_property", "volume", percent.min(100)]))
            .await
            .map(drop)
    }

    /// mpv's volume in percent.
    pub async fn volume(&self) -> Result<f64> {
        self.command(json!(["get_property", "volume"]))
            .await?
            .as_f64()
            .context("mpv volume is not a number")
    }

    /// Playback speed in per mille of normal (1000 = 1x). Clamped to 0.9x-1.1x: only used
    /// for small sync nudges.
    pub async fn set_speed(&self, permille: i64) -> Result<()> {
        let speed = permille.clamp(900, 1_100) as f64 / 1000.0;
        self.command(json!(["set_property", "speed", speed]))
            .await
            .map(drop)
    }

    /// mpv's playback speed (1.0 = normal).
    pub async fn speed(&self) -> Result<f64> {
        self.command(json!(["get_property", "speed"]))
            .await?
            .as_f64()
            .context("mpv speed is not a number")
    }

    pub async fn set_paused(&self, paused: bool) -> Result<()> {
        self.command(json!(["set_property", "pause", paused]))
            .await
            .map(drop)
    }

    pub async fn stop(&self) -> Result<()> {
        self.command(json!(["stop"])).await.map(drop)
    }

    /// Current playback position, or `None` when nothing is loaded (or still loading).
    pub async fn position_ms(&self) -> Result<Option<i64>> {
        Ok(match self.raw(json!(["get_property", "time-pos"])).await? {
            Ok(v) => v.as_f64().map(|s| (s * 1000.0).round() as i64),
            Err(_) => None,
        })
    }

    /// Executes a core [`PlayerCmd`]. `locate` maps a track to its cached file.
    pub async fn apply(
        &self,
        cmd: PlayerCmd,
        locate: impl Fn(&TrackId) -> Option<PathBuf>,
    ) -> Result<()> {
        match cmd {
            PlayerCmd::Load {
                track,
                position_ms,
                paused,
            } => {
                let path =
                    locate(&track).with_context(|| format!("{} is not in the cache", track.0))?;
                self.load(&path, position_ms, paused).await
            }
            PlayerCmd::Seek(ms) => self.seek(ms).await,
            PlayerCmd::SetPaused(p) => self.set_paused(p).await,
            PlayerCmd::SetSpeed(permille) => self.set_speed(permille).await,
            PlayerCmd::Stop => self.stop().await,
        }
    }

    pub async fn quit(mut self) {
        let _ = self.raw(json!(["quit"])).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        // kill_on_drop handles an mpv that ignored `quit`.
    }
}

/// The mpv executable: `$CRABWAVE_MPV` if set, else `mpv` from `PATH`.
pub fn program() -> std::ffi::OsString {
    std::env::var_os("CRABWAVE_MPV").unwrap_or_else(|| "mpv".into())
}

fn secs(ms: i64) -> String {
    format!("{:.3}", ms as f64 / 1000.0)
}

async fn read_loop(
    read: impl AsyncRead + Unpin,
    pending: Pending,
    events: mpsc::UnboundedSender<MpvEvent>,
) {
    let mut read = BufReader::new(read);
    let mut line = Vec::new();
    while let Ok(Some(())) = read_line(&mut read, &mut line).await {
        let Ok(msg) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if let Some(id) = msg.get("request_id").and_then(Value::as_u64)
            && let Some(tx) = pending.lock().unwrap().remove(&id)
        {
            let _ = tx.send(msg);
            continue;
        }
        if let Some(name) = msg.get("event").and_then(Value::as_str) {
            let event = match name {
                "end-file" => MpvEvent::EndFile {
                    reason: msg
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                },
                other => MpvEvent::Other(other.to_owned()),
            };
            let _ = events.send(event);
        }
    }
    // Connection closed: dropping the senders fails every in-flight command.
    pending.lock().unwrap().clear();
}

/// Reads the next line into `line` (without the newline), skipping lines longer than
/// [`MAX_IPC_LINE`]. `None` at the end of the stream.
async fn read_line(
    read: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> std::io::Result<Option<()>> {
    loop {
        line.clear();
        let mut too_long = false;
        loop {
            let limit = (MAX_IPC_LINE + 1).saturating_sub(line.len()) as u64;
            let n = (&mut *read).take(limit).read_until(b'\n', line).await?;
            if n == 0 {
                return Ok(None);
            }
            if line.last() == Some(&b'\n') {
                break;
            }
            if line.len() > MAX_IPC_LINE {
                too_long = true; // keep reading to the newline, dropping what comes
                line.clear();
            }
        }
        if !too_long {
            line.pop();
            return Ok(Some(()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overlong_ipc_lines_are_skipped() {
        let mut input = Vec::new();
        input.extend_from_slice(b"{\"a\":1}\n");
        input.extend(std::iter::repeat_n(b'x', MAX_IPC_LINE * 3));
        input.extend_from_slice(b"\n{\"b\":2}\nlast");
        let mut read = BufReader::new(&input[..]);
        let mut line = Vec::new();
        let mut lines = Vec::new();
        while read_line(&mut read, &mut line).await.unwrap().is_some() {
            assert!(line.len() <= MAX_IPC_LINE);
            lines.push(String::from_utf8(line.clone()).unwrap());
        }
        // mpv ends every line with a newline: an unterminated tail is dropped.
        assert_eq!(lines, [r#"{"a":1}"#, r#"{"b":2}"#]);
    }
}

/// Platform-specific IPC with no address another local user (or program) could predict or
/// claim first. Unix: a socket pair, one end inherited by mpv (`--input-ipc-client=fd://N`),
/// so nothing appears in the filesystem. Windows (no fd passing in mpv): a named pipe with a
/// random 128-bit name.
mod ipc {
    use anyhow::{Context, Result};
    use tokio::process::{Child, Command};

    #[cfg(unix)]
    pub type Stream = tokio::net::UnixStream;
    #[cfg(windows)]
    pub type Stream = tokio::net::windows::named_pipe::NamedPipeClient;

    #[cfg(unix)]
    pub struct Endpoint {
        ours: std::os::unix::net::UnixStream,
        /// mpv's end: open until mpv is spawned, then closed here.
        theirs: std::os::unix::net::UnixStream,
    }

    #[cfg(unix)]
    impl Endpoint {
        pub fn prepare(command: &mut Command) -> Result<Self> {
            use std::os::fd::AsRawFd;
            let (ours, theirs) =
                std::os::unix::net::UnixStream::pair().context("creating mpv's IPC socket")?;
            let fd = theirs.as_raw_fd();
            command.arg(format!("--input-ipc-client=fd://{fd}"));
            // SAFETY: runs in the forked child before exec; fcntl is async-signal-safe.
            // Rust opens sockets close-on-exec: clear it so mpv inherits its end.
            unsafe {
                command.pre_exec(move || {
                    use std::io;
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            Ok(Self { ours, theirs })
        }

        pub async fn connect(self, _child: &mut Child) -> Result<Stream> {
            drop(self.theirs);
            self.ours.set_nonblocking(true)?;
            Ok(Stream::from_std(self.ours)?)
        }
    }

    #[cfg(windows)]
    pub struct Endpoint {
        address: String,
    }

    #[cfg(windows)]
    impl Endpoint {
        pub fn prepare(command: &mut Command) -> Result<Self> {
            let address = format!(r"\\.\pipe\crabwave-mpv-{}", random_hex());
            command.arg(format!("--input-ipc-server={address}"));
            Ok(Self { address })
        }

        /// Waits for mpv to create the pipe, then connects.
        pub async fn connect(self, child: &mut Child) -> Result<Stream> {
            use std::time::Duration;

            use anyhow::bail;

            const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
            let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
            loop {
                if let Some(status) = child.try_wait()? {
                    bail!("mpv exited during startup ({status})");
                }
                // Not found / busy until mpv has created the pipe: retry.
                match tokio::net::windows::named_pipe::ClientOptions::new().open(&self.address) {
                    Ok(stream) => return Ok(stream),
                    Err(e) if tokio::time::Instant::now() >= deadline => {
                        return Err(e).context("timed out connecting to mpv's IPC pipe");
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        }
    }

    /// 128 random bits as hex, from the OS-seeded keys of std's `RandomState` (no extra
    /// dependency; unpredictable to other processes, which is all a pipe name needs).
    #[cfg_attr(unix, allow(dead_code))]
    pub fn random_hex() -> String {
        use std::hash::{BuildHasher, Hasher};
        (0..2)
            .map(|i: u8| {
                let mut h = std::collections::hash_map::RandomState::new().build_hasher();
                h.write_u8(i);
                format!("{:016x}", h.finish())
            })
            .collect()
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn random_names_differ() {
            let (a, b) = (super::random_hex(), super::random_hex());
            assert_eq!(a.len(), 32);
            assert_ne!(a, b);
        }
    }
}
