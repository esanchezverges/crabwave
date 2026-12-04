//! crabwave terminal client.
//!
//! Wiring only: this binary connects `crabwave-core` to the real adapters
//! (yt-dlp, mpv, network; the room loop is in `room`, its screen state in `app`, drawn by
//! `ui`). Keep logic out of here.

use std::io::IsTerminal;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use crabwave_core::player::PlayerCmd;
use crabwave_core::protocol::{MAX_TITLE_CHARS, MAX_TRACK_MS, PeerId, sanitize_display};
use crabwave_fetch::Cache;
use crabwave_mpv::{Mpv, MpvEvent};
use crabwave_net::{Network, Ticket};
use tokio::io::{AsyncBufReadExt, BufReader};

mod app;
mod doctor;
mod input;
mod room;
mod ui;

/// Listen to a shared music queue with friends, peer to peer.
#[derive(Parser)]
#[command(name = "crabwave", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Download and play one track locally.
    Play {
        /// A URL, or search terms (first YouTube result).
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
    },
    /// Open a room and print a ticket for friends to join. The ticket stays the same
    /// across sessions (the host key is kept in your config directory).
    Host {
        /// Make a completely new ticket (new address and secret): old tickets stop working.
        #[arg(long)]
        new_ticket: bool,
        /// Make a new room secret only: old tickets stop working, the address stays.
        #[arg(long, conflicts_with = "new_ticket")]
        new_secret: bool,
        /// The longest track the room takes (1m to 12h), like 3h, 90m or 1h30m
        /// [default: 3h]. Change it live with /maxlength.
        #[arg(long, value_name = "LENGTH", value_parser = parse_length)]
        max_length: Option<i64>,
        #[command(flatten)]
        room: RoomArgs,
    },
    /// Join a room with the ticket the host shared.
    Join {
        ticket: Ticket,
        #[command(flatten)]
        room: RoomArgs,
    },
    /// Check that mpv and yt-dlp are installed, and how to install them.
    Doctor,
}

#[derive(clap::Args)]
struct RoomArgs {
    /// Your display name in the room [default: your OS user name].
    #[arg(long)]
    name: Option<String>,
    /// Localhost only: no relays or address lookup (for testing).
    #[arg(long)]
    local: bool,
    /// Line-based output instead of the full-screen UI (also used when not on a terminal).
    #[arg(long)]
    plain: bool,
    /// Play this many ms ahead of the room, to make up for slow audio output such as
    /// Bluetooth headphones (~150-250). Change it live with /offset.
    #[arg(long, value_name = "MS", default_value_t = 0, value_parser = parse_offset)]
    offset: i64,
}

fn parse_offset(text: &str) -> Result<i64, String> {
    input::parse_offset(text)
}

fn parse_length(text: &str) -> Result<i64, String> {
    input::parse_length(text)
}

impl RoomArgs {
    fn name(&self) -> String {
        self.name
            .clone()
            .or_else(|| std::env::var("USER").ok()) // Unix
            .or_else(|| std::env::var("USERNAME").ok()) // Windows
            .unwrap_or_else(|| "anon".into())
    }

    fn plain(&self) -> bool {
        self.plain || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal()
    }

    fn network(&self) -> Network {
        if self.local {
            Network::Localhost
        } else {
            Network::Internet
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Play { query } => play(&query.join(" ")).await,
        Command::Doctor => doctor::run().await,
        Command::Host {
            new_ticket,
            new_secret,
            max_length,
            room,
        } => {
            let rotate = match (new_ticket, new_secret) {
                (true, _) => crabwave_net::Rotate::All,
                (_, true) => crabwave_net::Rotate::Secret,
                _ => crabwave_net::Rotate::Nothing,
            };
            let keys = crabwave_net::load_host_keys(&crabwave_net::default_config_dir()?, rotate)?;
            eprintln!("opening room…");
            let (ticket, mut link, handle) =
                crabwave_net::host(&room.name(), room.network(), keys).await?;
            println!(
                "room open. share this ticket:\n\n{ticket}\n\nfriends join with: crabwave join <ticket>\n"
            );
            let options = room::Options {
                ticket: ticket.to_string(),
                is_host: true,
                plain: room.plain(),
                offset_ms: room.offset,
                max_length_ms: max_length,
            };
            let result = room::run(&mut link, options).await;
            handle.shutdown().await;
            result
        }
        Command::Join { ticket, room } => {
            eprintln!("connecting…");
            let mut link = crabwave_net::join(&ticket, &room.name(), room.network()).await?;
            let options = room::Options {
                ticket: ticket.to_string(),
                is_host: false,
                plain: room.plain(),
                offset_ms: room.offset,
                max_length_ms: None,
            };
            let result = room::run(&mut link, options).await;
            link.leave().await;
            result
        }
    }
}

/// A peer name as safe terminal text. The host validates names, but a joiner should not
/// have to trust the host with its terminal.
fn show(peer: &PeerId) -> String {
    sanitize_display(&peer.0, 64)
}

async fn play(query: &str) -> Result<()> {
    let cache = Cache::new(Cache::default_dir())?;
    let (_session, _) = cache.start_session()?;

    eprintln!("resolving {query:?}…");
    let track = cache.resolve(query, MAX_TRACK_MS).await?;
    let length = track
        .duration_ms
        .map(clock)
        .unwrap_or_else(|| "live".into());
    println!(
        "♪ {} [{length}]",
        sanitize_display(&track.title, MAX_TITLE_CHARS)
    );

    eprintln!("downloading…");
    cache.download(&track).await?;

    let (mpv, mut events) = Mpv::spawn(&[]).await?;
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
                // A slow mpv (e.g. an audio device waking up) is not fatal: it still runs
                // the command once it catches up.
                let report = |e: anyhow::Error| {
                    if crabwave_mpv::is_timeout(&e) {
                        eprintln!("mpv is not responding (audio device waking up?), try again");
                        Ok(())
                    } else {
                        Err(e)
                    }
                };
                if let Some(cmd) = cmd
                    && let Err(e) = mpv.apply(cmd, |id| cache.find(id)).await
                {
                    report(e)?;
                }
                // Give mpv a moment to apply a seek before reporting.
                tokio::time::sleep(Duration::from_millis(50)).await;
                match mpv.position_ms().await {
                    Ok(Some(pos)) => {
                        let state = if paused { "paused" } else { "playing" };
                        println!("{state} {} / {length}", clock(pos));
                    }
                    Ok(None) => {}
                    Err(e) => report(e)?,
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
