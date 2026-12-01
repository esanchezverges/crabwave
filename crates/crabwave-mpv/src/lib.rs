//! Drives an mpv process over its JSON IPC channel: a Unix socket, or a named
//! pipe on Windows (see the `ipc` module).
//!
//! One `Mpv` owns one child process started with `--idle`, so it stays alive
//! between tracks. Commands are matched to replies by `request_id`; unsolicited
//! events (like `end-file`) arrive on the channel returned by [`Mpv::spawn`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use crabwave_core::player::PlayerCmd;
use crabwave_core::protocol::TrackId;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader, WriteHalf};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Value>>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpvEvent {
    /// A file stopped playing. `reason` is mpv's: "eof", "stop", "quit", "error", "redirect".
    EndFile {
        reason: String,
    },
    Other(String),
}

pub struct Mpv {
    child: Child,
    writer: Mutex<WriteHalf<ipc::Stream>>,
    pending: Pending,
    next_id: AtomicU64,
    address: String,
}

impl Mpv {
    /// Starts a private mpv instance. Pass `["--ao=null"]` in `extra_args` for silent tests.
    pub async fn spawn(extra_args: &[&str]) -> Result<(Self, mpsc::UnboundedReceiver<MpvEvent>)> {
        let address = ipc::new_address();
        ipc::cleanup(&address);
        let mut child = Command::new(program())
            .args(["--idle=yes", "--no-video", "--no-terminal", "--no-config"])
            // Own entry in the system volume mixer, so per-app settings saved for the
            // user's regular mpv (volume, balance) don't apply to crabwave.
            .arg("--audio-client-name=crabwave")
            .arg(format!("--input-ipc-server={address}"))
            .args(extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("could not start mpv (run `crabwave doctor`)")?;

        let stream = connect(&address, &mut child).await?;
        let (read, write) = tokio::io::split(stream);
        let pending = Pending::default();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        tokio::spawn(read_loop(read, pending.clone(), events_tx));

        let mpv = Self {
            child,
            writer: Mutex::new(write),
            pending,
            next_id: AtomicU64::new(1),
            address,
        };
        Ok((mpv, events_rx))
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

        let reply = tokio::time::timeout(REPLY_TIMEOUT, rx)
            .await
            .context("mpv did not reply in time")?
            .map_err(|_| anyhow!("mpv closed the IPC connection"))?;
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
        // mpv >= 0.38: loadfile <url> <flags> <index> <options>
        self.command(json!(["loadfile", path, "replace", -1, options]))
            .await
            .map(drop)
    }

    pub async fn seek(&self, position_ms: i64) -> Result<()> {
        self.command(json!(["seek", secs(position_ms), "absolute+exact"]))
            .await
            .map(drop)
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
            PlayerCmd::Stop => self.stop().await,
        }
    }

    pub async fn quit(mut self) {
        let _ = self.raw(json!(["quit"])).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        ipc::cleanup(&self.address);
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

/// Waits for mpv to create its IPC endpoint and connects to it.
async fn connect(address: &str, child: &mut Child) -> Result<ipc::Stream> {
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("mpv exited during startup ({status})");
        }
        match ipc::open(address).await {
            Ok(stream) => return Ok(stream),
            Err(e) if tokio::time::Instant::now() >= deadline => {
                return Err(e).context("timed out connecting to mpv's IPC endpoint");
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

async fn read_loop(
    read: impl AsyncRead + Unpin,
    pending: Pending,
    events: mpsc::UnboundedSender<MpvEvent>,
) {
    let mut lines = BufReader::new(read).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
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

/// Platform-specific IPC: mpv's `--input-ipc-server` is a Unix socket path on
/// Unix and a named pipe (`\\.\pipe\...`) on Windows.
mod ipc {
    use std::io;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(unix)]
    pub type Stream = tokio::net::UnixStream;
    #[cfg(windows)]
    pub type Stream = tokio::net::windows::named_pipe::NamedPipeClient;

    /// A fresh address, unique per process and per mpv instance.
    pub fn new_address() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "crabwave-mpv-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        #[cfg(unix)]
        return std::env::temp_dir()
            .join(format!("{name}.sock"))
            .to_string_lossy()
            .into_owned();
        #[cfg(windows)]
        return format!(r"\\.\pipe\{name}");
    }

    pub async fn open(address: &str) -> io::Result<Stream> {
        #[cfg(unix)]
        return tokio::net::UnixStream::connect(address).await;
        // Not found / busy until mpv has created the pipe: the caller retries.
        #[cfg(windows)]
        return tokio::net::windows::named_pipe::ClientOptions::new().open(address);
    }

    /// Removes a stale socket file. Named pipes vanish on their own.
    pub fn cleanup(address: &str) {
        #[cfg(unix)]
        let _ = std::fs::remove_file(address);
        #[cfg(windows)]
        let _ = address;
    }
}
