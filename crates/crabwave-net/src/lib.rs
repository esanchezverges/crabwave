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
mod key;
mod names;
mod status;
mod ticket;

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use crabwave_core::protocol::{Message, PeerId};
use iroh::Endpoint;
use iroh::endpoint::{ConnectionError, presets};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::status::Conns;

pub use client::join;
pub use frame::{MAX_FRAME, read_frame, write_frame};
pub use host::{HostHandle, host};
pub use key::{HostKeys, RoomSecret, Rotate, SecretKey, default_config_dir, load_host_keys};
pub use names::{MAX_NAME_CHARS, unique_name, validate_name};
pub use status::{ConnStatus, Path, Remote};
pub use ticket::Ticket;

/// QUIC application protocol id. Bump the version on incompatible protocol changes, and
/// move the old one to [`OLD_ALPNS`].
pub const ALPN: &[u8] = b"crabwave/1";
/// Protocols of older releases. The host still accepts them, only to close the connection
/// with [`VERSION_MISMATCH`] instead of failing the TLS handshake without a word.
pub const OLD_ALPNS: &[&[u8]] = &[b"crabwave/0"];
/// Close reason for a joiner speaking an older protocol.
pub const VERSION_MISMATCH: &str =
    "incompatible crabwave version: this room needs crabwave 0.2 or newer, please upgrade";
/// Close reason for a joiner whose ticket has another room secret (rotated, or forged).
pub const WRONG_SECRET: &str = "wrong or old ticket: ask the host for the current one";
/// Close reason when too many joiners are mid-handshake at once.
pub const BUSY: &str = "the host is busy, try again in a few seconds";
/// Told to a connection replaced by a newer one from the same device.
pub const REPLACED: &str = "you joined again from this device; this older connection was closed";
/// Close reason when the room already has [`MAX_PEERS`](crabwave_core::protocol::MAX_PEERS) people.
pub const ROOM_FULL: &str = "the room is full";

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

/// The reason the other side gave for closing `conn`, if it closed it on purpose.
pub(crate) fn close_reason(err: &ConnectionError) -> Option<String> {
    match err {
        ConnectionError::ApplicationClosed(close) => Some(
            crabwave_core::protocol::sanitize_display(&String::from_utf8_lossy(&close.reason), 200),
        ),
        _ => None,
    }
}

/// `key` fixes the endpoint id (and so the ticket); `None` picks a random one.
pub(crate) async fn bind(
    network: Network,
    accept: bool,
    key: Option<SecretKey>,
) -> Result<Endpoint> {
    let builder = match network {
        Network::Internet => Endpoint::builder(presets::N0),
        Network::Localhost => {
            let localhost: SocketAddr = "127.0.0.1:0".parse()?;
            Endpoint::builder(presets::Minimal).bind_addr(localhost)?
        }
    };
    let builder = match key {
        Some(key) => builder.secret_key(key),
        None => builder,
    };
    let builder = if accept {
        let alpns = std::iter::once(ALPN).chain(OLD_ALPNS.iter().copied());
        builder.alpns(alpns.map(<[u8]>::to_vec).collect())
    } else {
        builder
    };
    builder
        .bind()
        .await
        .context("could not open a network endpoint")
}
