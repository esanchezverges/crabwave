//! crabwave terminal client.
//!
//! Wiring only: this binary connects `crabwave-core` to the real adapters
//! (yt-dlp, mpv, and later the network and TUI). Keep logic out of here.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use crabwave_core::player::PlayerCmd;
use crabwave_fetch::Cache;
use crabwave_mpv::{Mpv, MpvEvent};
use tokio::io::{AsyncBufReadExt, BufReader};

const USAGE: &str = "\
crabwave: listen to a shared music queue with friends, peer to peer.

Usage:
  crabwave play <url or search terms>   download and play one track locally
  crabwave --version";

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("play") if args.len() > 1 => play(&args[1..].join(" ")).await,
        Some("--version" | "-V") => {
            println!("crabwave {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

async fn play(query: &str) -> Result<()> {
    let cache = Cache::new(Cache::default_dir())?;

    eprintln!("resolving {query:?}…");
    let track = crabwave_fetch::resolve(query).await?;
    let length = track
        .duration_ms
        .map(clock)
        .unwrap_or_else(|| "live".into());
    println!("♪ {} [{length}]", track.title);

    eprintln!("downloading…");
    cache.download(&track).await?;

    let socket = std::env::temp_dir().join(format!("crabwave-mpv-{}.sock", std::process::id()));
    let (mpv, mut events) = Mpv::spawn(&socket, &[]).await?;
    let load = PlayerCmd::Load {
        track: track.id.clone(),
        position_ms: 0,
        paused: false,
    };
    mpv.apply(load, |id| cache.find(id)).await?;

    println!("controls: p = pause/resume · s <seconds> = seek · q = quit · enter = position");
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut paused = false;
    let result = loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(MpvEvent::EndFile { reason }) if reason == "eof" => break Ok(()),
                Some(MpvEvent::EndFile { reason }) if reason == "error" => break Err(anyhow::anyhow!("mpv could not play the file")),
                None => break Err(anyhow::anyhow!("mpv exited")),
                Some(_) => {}
            },
            line = stdin.next_line() => {
                let line = line.context("reading stdin")?;
                let cmd = match line.as_deref().map(str::trim) {
                    None | Some("q") => break Ok(()),
                    Some("p") => {
                        paused = !paused;
                        Some(PlayerCmd::SetPaused(paused))
                    }
                    Some(s) if s.starts_with("s ") => match s[2..].trim().parse::<f64>() {
                        Ok(secs) if secs >= 0.0 => Some(PlayerCmd::Seek((secs * 1000.0) as i64)),
                        _ => {
                            eprintln!("usage: s <seconds>");
                            None
                        }
                    },
                    Some("") => None,
                    Some(other) => {
                        eprintln!("unknown command {other:?}");
                        None
                    }
                };
                if let Some(cmd) = cmd {
                    mpv.apply(cmd, |id| cache.find(id)).await?;
                }
                // Give mpv a moment to apply a seek before reporting.
                tokio::time::sleep(Duration::from_millis(50)).await;
                if let Some(pos) = mpv.position_ms().await? {
                    let state = if paused { "paused" } else { "playing" };
                    println!("{state} {} / {length}", clock(pos));
                }
            }
        }
    };
    mpv.quit().await;
    result
}

fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}
