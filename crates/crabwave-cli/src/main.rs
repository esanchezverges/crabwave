//! crabwave terminal client.
//!
//! Wiring only: this binary connects `crabwave-core` to the real adapters
//! (yt-dlp, mpv, network, and later the TUI). Keep logic out of here.

use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use crabwave_core::leader::MAX_CHAT_LEN;
use crabwave_core::player::PlayerCmd;
use crabwave_core::protocol::{MAX_TITLE_CHARS, Message, PeerId, sanitize_display};
use crabwave_fetch::Cache;
use crabwave_mpv::{Mpv, MpvEvent};
use crabwave_net::{Link, Network, Ticket};
use tokio::io::{AsyncBufReadExt, BufReader};

mod doctor;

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
    /// Open a room and print a ticket for friends to join.
    Host {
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
}

impl RoomArgs {
    fn name(&self) -> String {
        self.name
            .clone()
            .or_else(|| std::env::var("USER").ok()) // Unix
            .or_else(|| std::env::var("USERNAME").ok()) // Windows
            .unwrap_or_else(|| "anon".into())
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
        Command::Host { room } => {
            eprintln!("opening room…");
            let (ticket, mut link, handle) =
                crabwave_net::host(&room.name(), room.network()).await?;
            println!(
                "room open. share this ticket:\n\n{ticket}\n\nfriends join with: crabwave join <ticket>\n"
            );
            let result = chat(&mut link).await;
            handle.shutdown().await;
            result
        }
        Command::Join { ticket, room } => {
            eprintln!("connecting…");
            let mut link = crabwave_net::join(&ticket, &room.name(), room.network()).await?;
            let result = chat(&mut link).await;
            link.leave().await;
            result
        }
    }
}

/// Line-based chat over a room link. Shared by host and joiners.
async fn chat(link: &mut Link) -> Result<()> {
    println!("you are {}. type to chat, /quit to leave.", show(&link.me));
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut roster: Vec<PeerId> = Vec::new();
    loop {
        tokio::select! {
            line = stdin.next_line() => match line.context("reading stdin")?.as_deref().map(str::trim) {
                None | Some("/quit") => return Ok(()),
                Some("") => {}
                Some(text) => {
                    let msg = Message::Chat { from: link.me.clone(), text: text.to_owned() };
                    link.tx.send(msg).await.context("disconnected from the room")?;
                }
            },
            msg = link.rx.recv() => match msg {
                None => {
                    println!("* disconnected from the room");
                    return Ok(());
                }
                Some(Message::Chat { from, text }) => {
                    println!("[{}] {}", show(&from), sanitize_display(&text, MAX_CHAT_LEN));
                }
                Some(Message::Roster { peers }) => {
                    if roster.is_empty() {
                        let names: Vec<String> = peers.iter().map(show).collect();
                        println!("* in the room: {}", names.join(", "));
                    } else {
                        for p in peers.iter().filter(|p| !roster.contains(p)) {
                            println!("* {} joined", show(p));
                        }
                        for p in roster.iter().filter(|p| !peers.contains(p)) {
                            println!("* {} left", show(p));
                        }
                    }
                    roster = peers;
                }
                Some(_) => {}
            },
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

    eprintln!("resolving {query:?}…");
    let track = crabwave_fetch::resolve(query).await?;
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
