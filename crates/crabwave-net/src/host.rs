//! Host side: accepts connections, runs the handshake, and owns the core `Leader`.
//!
//! One **leader task** owns all room state (the `Leader` and each peer's outgoing
//! channel), so name assignment and message ordering never race. Connection tasks
//! only translate between QUIC streams and `Event`s.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crabwave_core::leader::{Leader, LeaderEffect};
use crabwave_core::protocol::{MAX_PEERS, Message, PeerId};
use iroh::endpoint::{Connection, Incoming};
use iroh::{Endpoint, EndpointAddr};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior, timeout};

use crate::frame::{read_frame, write_frame};
use crate::names::{unique_name, validate_name};
use crate::status::{Conns, Remote};
use crate::{ALPN, Link, Network, ROOM_FULL, SecretKey, Ticket, VERSION_MISMATCH, bind};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const ONLINE_TIMEOUT: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(50);
/// Per-peer outgoing buffer. A peer this far behind is disconnected, not waited for.
const PEER_BUFFER: usize = 1024;

enum Event {
    Join {
        wanted: String,
        tx: mpsc::Sender<Message>,
        /// `None`: the room is full.
        reply: oneshot::Sender<Option<PeerId>>,
    },
    Msg {
        from: PeerId,
        msg: Message,
    },
    Left {
        peer: PeerId,
    },
}

/// Keeps the room open. Dropping it does not close the room; call [`HostHandle::shutdown`].
pub struct HostHandle {
    endpoint: Endpoint,
}

impl HostHandle {
    pub async fn shutdown(self) {
        self.endpoint.close().await;
    }
}

/// A connection the host turns away on purpose, with the reason the joiner is told.
#[derive(Debug)]
struct Refused(&'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

/// Opens a room. The host is also a member, named `name`, using the returned [`Link`].
///
/// `key` is the host's identity: the same key gives a ticket that keeps working across
/// sessions (see [`load_or_create_key`](crate::load_or_create_key)); `None` makes a
/// one-off room.
pub async fn host(
    name: &str,
    network: Network,
    key: Option<SecretKey>,
) -> Result<(Ticket, Link, HostHandle)> {
    let me = PeerId(validate_name(name)?);
    let endpoint = bind(network, true, key).await?;
    if network == Network::Internet {
        // Wait for a relay so the ticket includes it; carry on without one when offline.
        let _ = timeout(ONLINE_TIMEOUT, endpoint.online()).await;
    }
    let ticket = room_ticket(endpoint.addr(), network);

    let (events_tx, events_rx) = mpsc::channel(PEER_BUFFER);
    let (to_ui, ui_rx) = mpsc::channel(PEER_BUFFER);
    let (ui_tx, mut from_ui) = mpsc::channel::<Message>(PEER_BUFFER);

    // The host's own UI is a peer like any other, over an in-memory link.
    let local_events = events_tx.clone();
    let local_me = me.clone();
    tokio::spawn(async move {
        while let Some(msg) = from_ui.recv().await {
            let event = Event::Msg {
                from: local_me.clone(),
                msg,
            };
            if local_events.send(event).await.is_err() {
                break;
            }
        }
    });

    let writers = HashMap::from([(me.clone(), to_ui)]);
    tokio::spawn(leader_task(Leader::new(me.clone()), writers, events_rx));
    let conns = Conns::default();
    tokio::spawn(accept_loop(endpoint.clone(), events_tx, conns.clone()));

    let link = Link {
        me,
        tx: ui_tx,
        rx: ui_rx,
        task: None,
        conns,
    };
    Ok((ticket, link, HostHandle { endpoint }))
}

/// The ticket for a host at `addr`.
///
/// Internet: id + relay is enough, since iroh hole-punches to a direct path through the
/// relay. That keeps tickets short, doesn't hand out every LAN/docker IP of the host, and
/// makes the ticket the same every session for a persistent key (as long as the host's
/// home relay is the same; an old ticket keeps working after a relay change, see
/// `docs/PROTOCOL.md`).
fn room_ticket(mut addr: EndpointAddr, network: Network) -> Ticket {
    if network == Network::Internet && addr.relay_urls().next().is_some() {
        addr.addrs.retain(|a| a.is_relay());
    }
    Ticket(addr)
}

async fn leader_task(
    mut leader: Leader,
    mut writers: HashMap<PeerId, mpsc::Sender<Message>>,
    mut events: mpsc::Receiver<Event>,
) {
    let start = Instant::now();
    let now = || start.elapsed().as_millis() as i64;
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        let effects = tokio::select! {
            event = events.recv() => match event {
                None => break,
                Some(Event::Join { wanted, tx, reply }) => {
                    if writers.len() >= MAX_PEERS {
                        let _ = reply.send(None);
                        continue;
                    }
                    let id = unique_name(writers.keys(), &wanted);
                    // Welcome goes first on this peer's channel, before Queue and Roster.
                    if tx.try_send(Message::Welcome { you: id.clone() }).is_err()
                        || reply.send(Some(id.clone())).is_err()
                    {
                        continue; // connection already gone
                    }
                    writers.insert(id.clone(), tx);
                    leader.peer_joined(id, now())
                }
                Some(Event::Msg { from, msg }) => leader.handle(&from, msg, now()),
                Some(Event::Left { peer }) => {
                    writers.remove(&peer);
                    leader.peer_left(&peer, now())
                }
            },
            _ = tick.tick() => leader.tick(now()),
        };

        let mut too_slow = Vec::new();
        for effect in effects {
            let (targets, msg): (Vec<&PeerId>, Message) = match &effect {
                LeaderEffect::Send { to, msg } => (vec![to], msg.clone()),
                LeaderEffect::Broadcast(msg) => (writers.keys().collect(), msg.clone()),
            };
            for to in targets {
                if let Some(w) = writers.get(to)
                    && w.try_send(msg.clone()).is_err()
                {
                    too_slow.push(to.clone());
                }
            }
        }
        // Dropping a writer closes that connection; its task then reports `Left`.
        for peer in too_slow {
            writers.remove(&peer);
        }
    }
}

async fn accept_loop(endpoint: Endpoint, events: mpsc::Sender<Event>, conns: Conns) {
    while let Some(incoming) = endpoint.accept().await {
        tokio::spawn(serve(incoming, events.clone(), conns.clone()));
    }
}

async fn serve(incoming: Incoming, events: mpsc::Sender<Event>, conns: Conns) {
    let Ok(conn) = incoming.await else { return };
    let result = if conn.alpn() == ALPN {
        serve_connection(&conn, &events, &conns).await
    } else {
        Err(Refused(VERSION_MISMATCH).into())
    };
    conns.remove(&conn);
    let reason = match &result {
        Ok(()) => "bye",
        Err(e) => e
            .downcast_ref::<Refused>()
            .map_or("protocol error", |r| r.0),
    };
    conn.close(0u32.into(), reason.as_bytes());
}

async fn serve_connection(
    conn: &Connection,
    events: &mpsc::Sender<Event>,
    conns: &Conns,
) -> Result<()> {
    let (mut send, mut recv) = timeout(HANDSHAKE_TIMEOUT, conn.accept_bi())
        .await
        .context("handshake timeout")??;
    let wanted = match timeout(HANDSHAKE_TIMEOUT, read_frame(&mut recv))
        .await
        .context("handshake timeout")??
    {
        Some(Message::Hello { name }) => validate_name(&name)?,
        other => bail!("expected hello, got {other:?}"),
    };

    let (tx, mut rx) = mpsc::channel(PEER_BUFFER);
    let (reply, assigned) = oneshot::channel();
    events.send(Event::Join { wanted, tx, reply }).await?;
    let me = assigned.await?.ok_or(Refused(ROOM_FULL))?;
    // Listed only once joined: rogue or half-open connections never show up.
    conns.add(Remote::Peer(me.clone()), conn.clone());

    let writer = async {
        while let Some(msg) = rx.recv().await {
            write_frame(&mut send, &msg).await?;
        }
        send.finish()?;
        anyhow::Ok(())
    };
    let reader = async {
        while let Some(msg) = read_frame(&mut recv).await? {
            events
                .send(Event::Msg {
                    from: me.clone(),
                    msg,
                })
                .await?;
        }
        anyhow::Ok(())
    };
    let result = tokio::select! {
        r = writer => r,
        r = reader => r,
    };
    let _ = events.send(Event::Left { peer: me }).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{RelayUrl, TransportAddr};

    #[test]
    fn internet_tickets_depend_only_on_the_key_and_the_relay() {
        let key = SecretKey::generate();
        let relay: RelayUrl = "https://euc1-1.relay.n0.iroh-canary.iroh.link./"
            .parse()
            .unwrap();
        let session = |ip: &str| {
            let ip = TransportAddr::Ip(ip.parse().unwrap());
            EndpointAddr::from_parts(key.public(), [TransportAddr::Relay(relay.clone()), ip])
        };
        let first = room_ticket(session("192.168.1.20:40000"), Network::Internet);
        let second = room_ticket(session("10.0.0.7:51234"), Network::Internet);
        assert_eq!(first.to_string(), second.to_string());
        assert_eq!(first.0.addrs.len(), 1, "relay only");

        let local = room_ticket(session("127.0.0.1:40000"), Network::Localhost);
        assert_eq!(
            local.0.addrs.len(),
            2,
            "localhost tickets keep the direct address"
        );
    }
}
