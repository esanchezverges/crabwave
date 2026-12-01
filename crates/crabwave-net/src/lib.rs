//! Peer-to-peer rooms for crabwave over iroh (QUIC with hole-punching and relay fallback).
//!
//! - [`host`] creates a room: it runs the core `Leader` and returns a [`Ticket`] to share.
//! - [`join`] connects to a room with that ticket.
//!
//! Both give the UI the same [`Link`]: send `Message`s on `tx`, receive them on `rx`,
//! and see how each connection is carried with [`Link::connections`].
//! Wire format and handshake: `docs/PROTOCOL.md`.

mod client;
mod frame;
mod host;
mod names;
mod status;
mod ticket;

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use crabwave_core::protocol::{Message, PeerId};
use iroh::Endpoint;
use iroh::endpoint::presets;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::status::Conns;

pub use client::join;
pub use frame::{MAX_FRAME, read_frame, write_frame};
pub use host::{HostHandle, host};
pub use names::{MAX_NAME_CHARS, unique_name, validate_name};
pub use status::{ConnStatus, Path, Remote};
pub use ticket::Ticket;

/// QUIC application protocol id. Bump the version on incompatible protocol changes.
pub const ALPN: &[u8] = b"crabwave/0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// Relays, hole-punching and address lookup via n0's public infrastructure.
    Internet,
    /// 127.0.0.1 only, no relay, no lookup. For tests and offline experiments.
    Localhost,
}

/// The UI's connection to the room.
pub struct Link {
    /// The id the host assigned to us (our name, made unique).
    pub me: PeerId,
    pub tx: mpsc::Sender<Message>,
    pub rx: mpsc::Receiver<Message>,
    /// Joiner only: the task that owns the connection, awaited by [`Link::leave`].
    task: Option<JoinHandle<()>>,
    conns: Conns,
}

impl Link {
    /// How each live connection is carried right now: a joiner sees its one connection to
    /// the host, the host one per joined peer (its own member link is in-memory, not listed).
    /// Cheap enough to call every UI frame.
    pub fn connections(&self) -> Vec<ConnStatus> {
        self.conns.snapshot()
    }

    /// Leaves the room, waiting briefly so the host is told right away instead of
    /// noticing a timeout. Just dropping the link also leaves, but not promptly if
    /// the process exits right after.
    pub async fn leave(self) {
        let Link { tx, rx, task, .. } = self;
        drop((tx, rx));
        if let Some(task) = task {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}

pub(crate) async fn bind(network: Network, accept: bool) -> Result<Endpoint> {
    let builder = match network {
        Network::Internet => Endpoint::builder(presets::N0),
        Network::Localhost => {
            let localhost: SocketAddr = "127.0.0.1:0".parse()?;
            Endpoint::builder(presets::Minimal).bind_addr(localhost)?
        }
    };
    let builder = if accept {
        builder.alpns(vec![ALPN.to_vec()])
    } else {
        builder
    };
    builder
        .bind()
        .await
        .context("could not open a network endpoint")
}
