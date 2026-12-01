//! How each connection is carried (direct or relayed) and its round-trip time.
//!
//! Read from iroh's live path info on every call ([`Link::connections`]), so it follows
//! hole-punching as it happens: a connection usually starts on the relay and switches to
//! a direct path once one is found.
//!
//! [`Link::connections`]: crate::Link::connections

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabwave_core::protocol::PeerId;
use iroh::endpoint::Connection;

/// Who is at the other end of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// The room's host (seen by a joiner; the protocol does not tell joiners the host's
    /// `PeerId`).
    Host,
    /// A joined peer (seen by the host).
    Peer(PeerId),
}

/// How a connection's traffic currently travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// Straight over UDP/IP between the two machines (hole-punched, LAN or localhost).
    Direct,
    /// Through an iroh relay server.
    Relay,
    /// No path selected yet, or a transport that is neither.
    Unknown,
}

/// A snapshot of one connection, from [`Link::connections`](crate::Link::connections).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnStatus {
    pub peer: Remote,
    pub path: Path,
    /// QUIC's smoothed round-trip estimate for the selected path, if there is one.
    pub rtt: Option<Duration>,
}

/// The live connections behind a [`Link`](crate::Link), shared with the tasks that own them.
#[derive(Clone, Default)]
pub(crate) struct Conns(Arc<Mutex<Vec<(Remote, Connection)>>>);

impl Conns {
    pub(crate) fn add(&self, peer: Remote, conn: Connection) {
        self.lock().push((peer, conn));
    }

    /// Removes this exact connection (not just any with the same `peer`: a name can be
    /// reused by a new connection before the old one is removed).
    pub(crate) fn remove(&self, conn: &Connection) {
        self.lock()
            .retain(|(_, c)| c.stable_id() != conn.stable_id());
    }

    pub(crate) fn snapshot(&self) -> Vec<ConnStatus> {
        self.lock()
            .iter()
            .filter(|(_, conn)| conn.close_reason().is_none())
            .map(|(peer, conn)| status(peer.clone(), conn))
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(Remote, Connection)>> {
        // The data stays consistent even if a holder panicked: every update is one call.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn status(peer: Remote, conn: &Connection) -> ConnStatus {
    let paths = conn.paths();
    let selected = paths.iter().find(|p| p.is_selected());
    let (path, rtt) = match selected {
        Some(p) if p.is_ip() => (Path::Direct, Some(p.rtt())),
        Some(p) if p.is_relay() => (Path::Relay, Some(p.rtt())),
        Some(p) => (Path::Unknown, Some(p.rtt())),
        None => (Path::Unknown, None),
    };
    ConnStatus { peer, path, rtt }
}
