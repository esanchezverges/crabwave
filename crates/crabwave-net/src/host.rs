//! Host side: accepts connections, runs the handshake, and owns the core `Leader`.
//!
//! One **leader task** owns all room state (the `Leader` and each member's outgoing
//! channel, keyed by connection), so name assignment and message ordering never race.
//! Connection tasks only translate between QUIC streams and `Event`s.

use std::collections::HashMap;
use std::fs::File;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crabwave_core::leader::{Leader, LeaderEffect};
use crabwave_core::protocol::{HostMs, MAX_PEERS, Message, PeerId};
use iroh::endpoint::{Connection, Incoming};
use iroh::{Endpoint, EndpointAddr, EndpointId};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior, timeout};

use crate::frame::{read_frame, write_frame};
use crate::key::{HostKeys, RoomSecret};
use crate::names::{unique_name, validate_name};
use crate::status::{Conns, Remote};
use crate::{
    ALPN, Link, Network, REPLACED, ROOM_FULL, Ticket, VERSION_MISMATCH, WRONG_SECRET, bind,
};

/// For the QUIC (TLS) handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// After QUIC, for opening the stream and sending `hello`, together. Short: until then the
/// connection holds a handshake slot without having shown the room secret.
pub(crate) const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
const ONLINE_TIMEOUT: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(50);
/// Per-peer outgoing buffer. A peer this far behind is disconnected, not waited for.
const PEER_BUFFER: usize = 1024;
/// Connections between accept and the end of the handshake. More are refused at once, so
/// half-open connections can't pile up (each lasts at most [`HANDSHAKE_TIMEOUT`] plus
/// [`HELLO_TIMEOUT`]).
pub(crate) const MAX_HANDSHAKES: usize = 16;
/// How long a closing connection may take to deliver what was queued for it (a kick notice).
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Identifies one connection for its whole life. Names can be reused by a later
/// connection; connection ids never are.
type ConnId = u64;
/// The host's own member, over an in-memory link.
const LOCAL: ConnId = 0;

enum Event {
    Join {
        conn: ConnId,
        remote: EndpointId,
        wanted: String,
        tx: mpsc::Sender<Message>,
        reply: oneshot::Sender<Result<PeerId, &'static str>>,
    },
    Msg {
        conn: ConnId,
        msg: Message,
    },
    Left {
        conn: ConnId,
    },
}

/// Keeps the room open. Dropping it does not close the room; call [`HostHandle::shutdown`].
pub struct HostHandle {
    endpoint: Endpoint,
    /// The identity's lock file, released when the room closes.
    _lock: Option<File>,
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
/// `keys` is the host's identity: the same keys give a ticket that keeps working across
/// sessions (see [`load_host_keys`](crate::load_host_keys));
/// [`HostKeys::ephemeral`] makes a one-off room.
pub async fn host(
    name: &str,
    network: Network,
    keys: HostKeys,
) -> Result<(Ticket, Link, HostHandle)> {
    let me = PeerId(validate_name(name)?);
    let HostKeys { key, secret, lock } = keys;
    let endpoint = bind(network, true, Some(key)).await?;
    if network == Network::Internet {
        // Wait for a relay so the ticket includes it; carry on without one when offline.
        let _ = timeout(ONLINE_TIMEOUT, endpoint.online()).await;
    }
    let ticket = room_ticket(endpoint.addr(), network, secret.clone());

    let (events_tx, events_rx) = mpsc::channel(PEER_BUFFER);
    let (ui_tx, mut from_ui) = mpsc::channel::<Message>(PEER_BUFFER);

    // The host's own UI is a member like any other, over an in-memory link.
    let local_events = events_tx.clone();
    tokio::spawn(async move {
        while let Some(msg) = from_ui.recv().await {
            let event = Event::Msg { conn: LOCAL, msg };
            if local_events.send(event).await.is_err() {
                break;
            }
        }
    });
    // The leader never waits on anyone, but the host's own screen must never be dropped
    // for being slow (that would close the room): it gets a [`LocalOutbox`], fed to the UI
    // in order by a task that waits as long as the UI needs.
    let (local_out, local_rx) = LocalOutbox::new();
    let (to_ui, ui_rx) = mpsc::channel(PEER_BUFFER);
    tokio::spawn(async move {
        while let Some(msg) = local_rx.next().await {
            if to_ui.send(msg).await.is_err() {
                break;
            }
        }
    });

    let room = Room::new(me.clone(), local_out);
    tokio::spawn(leader_task(room, events_rx));
    let conns = Conns::default();
    let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
    tokio::spawn(accept_loop(
        endpoint.clone(),
        events_tx,
        conns.clone(),
        handshakes,
        secret,
    ));

    let link = Link {
        me,
        tx: ui_tx,
        rx: ui_rx,
        task: None,
        conns,
    };
    let handle = HostHandle {
        endpoint,
        _lock: lock,
    };
    Ok((ticket, link, handle))
}

/// The ticket for a host at `addr`.
///
/// Internet: id + relay is enough, since iroh hole-punches to a direct path through the
/// relay. That keeps tickets short, doesn't hand out every LAN/docker IP of the host, and
/// makes the ticket the same every session for a persistent key (as long as the host's
/// home relay is the same; an old ticket keeps working after a relay change, see
/// `docs/PROTOCOL.md`).
fn room_ticket(mut addr: EndpointAddr, network: Network, secret: RoomSecret) -> Ticket {
    if network == Network::Internet && addr.relay_urls().next().is_some() {
        addr.addrs.retain(|a| a.is_relay());
    }
    Ticket { addr, secret }
}

/// Messages waiting for the host's own UI beyond these are dropped, oldest first.
/// State messages don't count: only the latest of each kind waits (see [`LocalOutbox`]).
const LOCAL_EVENTS: usize = 4 * PEER_BUFFER;

/// The host's own outbox: never full, never "too slow", and still bounded. Queue, roster
/// and readiness messages are state: a newer one replaces one still waiting, so a flood of
/// changes can't pile up full queues while the UI is busy. Other messages (chat, pongs,
/// notices) keep their order, at most [`LOCAL_EVENTS`] of them.
struct LocalOutbox(Arc<LocalShared>);

/// Reading end of a [`LocalOutbox`]; ends once the outbox is dropped and drained.
struct LocalInbox(Arc<LocalShared>);

#[derive(Default)]
struct LocalShared {
    pending: std::sync::Mutex<(std::collections::VecDeque<Message>, bool)>,
    ready: tokio::sync::Notify,
}

impl LocalOutbox {
    fn new() -> (Self, LocalInbox) {
        let shared = Arc::new(LocalShared::default());
        (Self(shared.clone()), LocalInbox(shared))
    }

    fn send(&self, msg: Message) {
        let kind = |m: &Message| match m {
            Message::Queue(_) => Some(0),
            Message::Roster { .. } => Some(1),
            Message::Readiness { .. } => Some(2),
            _ => None,
        };
        let mut guard = self.0.pending.lock().unwrap();
        let pending = &mut guard.0;
        match kind(&msg) {
            Some(k) => pending.retain(|m| kind(m) != Some(k)),
            None => {
                if pending.iter().filter(|m| kind(m).is_none()).count() >= LOCAL_EVENTS
                    && let Some(i) = pending.iter().position(|m| kind(m).is_none())
                {
                    pending.remove(i);
                }
            }
        }
        pending.push_back(msg);
        drop(guard);
        self.0.ready.notify_one();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.pending.lock().unwrap().0.len()
    }
}

impl Drop for LocalOutbox {
    fn drop(&mut self) {
        self.0.pending.lock().unwrap().1 = true;
        self.0.ready.notify_one();
    }
}

impl LocalInbox {
    async fn next(&self) -> Option<Message> {
        loop {
            {
                let mut guard = self.0.pending.lock().unwrap();
                if let Some(msg) = guard.0.pop_front() {
                    return Some(msg);
                }
                if guard.1 {
                    return None;
                }
            }
            self.0.ready.notified().await;
        }
    }
}

enum Outbox {
    Local(LocalOutbox),
    Remote {
        tx: mpsc::Sender<Message>,
        remote: EndpointId,
    },
}

struct Member {
    name: PeerId,
    out: Outbox,
}

/// The leader plus who is behind each connection. No I/O: unit-tested below.
struct Room {
    leader: Leader,
    members: HashMap<ConnId, Member>,
    start: Instant,
}

impl Room {
    fn new(host: PeerId, local: LocalOutbox) -> Self {
        let member = Member {
            name: host.clone(),
            out: Outbox::Local(local),
        };
        Self {
            leader: Leader::new(host),
            members: HashMap::from([(LOCAL, member)]),
            start: Instant::now(),
        }
    }

    fn now(&self) -> HostMs {
        self.start.elapsed().as_millis() as HostMs
    }

    fn conn_of(&self, name: &PeerId) -> Option<ConnId> {
        self.members
            .iter()
            .find(|(_, m)| m.name == *name)
            .map(|(c, _)| *c)
    }

    /// Admits `conn` as `wanted` (made unique), replacing an older connection from the
    /// same device. Welcome is queued first on `tx`, before Queue and Roster.
    fn join(
        &mut self,
        conn: ConnId,
        remote: EndpointId,
        wanted: &str,
        tx: mpsc::Sender<Message>,
        reply: oneshot::Sender<Result<PeerId, &'static str>>,
    ) {
        // One connection per device: a reconnecting peer replaces its stale connection
        // (and one device can't fill the room by itself).
        let older = self.members.iter().find_map(|(c, m)| match m.out {
            Outbox::Remote { remote: r, .. } if r == remote => Some(*c),
            _ => None,
        });
        if let Some(older) = older {
            if let Some(Outbox::Remote { tx, .. }) = self.members.get(&older).map(|m| &m.out) {
                let _ = tx.try_send(Message::Notice {
                    text: REPLACED.into(),
                });
            }
            let effects = self.left(older);
            self.apply(effects);
        }
        if self.members.len() >= MAX_PEERS {
            let _ = reply.send(Err(ROOM_FULL));
            return;
        }
        let id = unique_name(self.members.values().map(|m| &m.name), wanted);
        if tx.try_send(Message::Welcome { you: id.clone() }).is_err()
            || reply.send(Ok(id.clone())).is_err()
        {
            return; // connection already gone: it won't report `Left`
        }
        let out = Outbox::Remote { tx, remote };
        self.members.insert(
            conn,
            Member {
                name: id.clone(),
                out,
            },
        );
        let effects = self.leader.peer_joined(id, self.now());
        self.apply(effects);
    }

    /// `conn` is gone. A stale report (the member was already removed) changes nothing,
    /// even if a newer connection now has the same name.
    fn left(&mut self, conn: ConnId) -> Vec<LeaderEffect> {
        if conn == LOCAL {
            return vec![];
        }
        match self.members.remove(&conn) {
            Some(m) => self.leader.peer_left(&m.name, self.now()),
            None => vec![],
        }
    }

    fn msg(&mut self, conn: ConnId, msg: Message) -> Vec<LeaderEffect> {
        let Some(name) = self.members.get(&conn).map(|m| m.name.clone()) else {
            return vec![]; // from a connection that was already removed
        };
        self.leader.handle(&name, msg, self.now())
    }

    fn tick(&mut self) -> Vec<LeaderEffect> {
        self.leader.tick(self.now())
    }

    /// Carries out the leader's effects. Removing a member (too slow, kicked) drops its
    /// outbox, which ends its connection once what is queued has been sent.
    fn apply(&mut self, effects: Vec<LeaderEffect>) {
        let mut work = std::collections::VecDeque::from(effects);
        while let Some(effect) = work.pop_front() {
            let (targets, msg): (Vec<ConnId>, Message) = match effect {
                LeaderEffect::Send { to, msg } => (self.conn_of(&to).into_iter().collect(), msg),
                LeaderEffect::Broadcast(msg) => (self.members.keys().copied().collect(), msg),
                LeaderEffect::Disconnect { peer } => {
                    // The leader already dropped it: no `peer_left`.
                    if let Some(c) = self.conn_of(&peer).filter(|c| *c != LOCAL) {
                        self.members.remove(&c);
                    }
                    continue;
                }
            };
            for conn in targets {
                let Some(member) = self.members.get(&conn) else {
                    continue;
                };
                let delivered = match &member.out {
                    Outbox::Local(local) => {
                        local.send(msg.clone()); // never "too slow"
                        true
                    }
                    Outbox::Remote { tx, .. } => tx.try_send(msg.clone()).is_ok(),
                };
                if !delivered {
                    work.extend(self.left(conn));
                }
            }
        }
    }
}

async fn leader_task(mut room: Room, mut events: mpsc::Receiver<Event>) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let effects = tokio::select! {
            event = events.recv() => match event {
                None => break,
                Some(Event::Join { conn, remote, wanted, tx, reply }) => {
                    room.join(conn, remote, &wanted, tx, reply);
                    continue;
                }
                Some(Event::Msg { conn, msg }) => room.msg(conn, msg),
                Some(Event::Left { conn }) => room.left(conn),
            },
            _ = tick.tick() => room.tick(),
        };
        room.apply(effects);
    }
}

async fn accept_loop(
    endpoint: Endpoint,
    events: mpsc::Sender<Event>,
    conns: Conns,
    handshakes: Arc<Semaphore>,
    secret: RoomSecret,
) {
    let mut next: ConnId = LOCAL;
    while let Some(incoming) = endpoint.accept().await {
        let Ok(permit) = handshakes.clone().try_acquire_owned() else {
            incoming.refuse(); // the joiner sees "refused" and is told to retry
            continue;
        };
        next += 1;
        let serving = Serving {
            conn: next,
            events: events.clone(),
            conns: conns.clone(),
            secret: secret.clone(),
        };
        tokio::spawn(serve(incoming, serving, permit));
    }
}

struct Serving {
    conn: ConnId,
    events: mpsc::Sender<Event>,
    conns: Conns,
    secret: RoomSecret,
}

async fn serve(incoming: Incoming, s: Serving, permit: OwnedSemaphorePermit) {
    let Ok(Ok(conn)) = timeout(HANDSHAKE_TIMEOUT, incoming).await else {
        return;
    };
    let result = if conn.alpn() == ALPN {
        serve_connection(&conn, &s, permit).await
    } else {
        Err(Refused(VERSION_MISMATCH).into())
    };
    s.conns.remove(&conn);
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
    s: &Serving,
    permit: OwnedSemaphorePermit,
) -> Result<()> {
    // One deadline for both steps, so a silent connection can't stretch it out.
    let hello = async {
        let (send, mut recv) = conn.accept_bi().await?;
        let first = read_frame(&mut recv).await?;
        anyhow::Ok((send, recv, first))
    };
    let (mut send, mut recv, first) = timeout(HELLO_TIMEOUT, hello)
        .await
        .context("handshake timeout")??;
    let (wanted, secret) = match first {
        Some(Message::Hello { name, secret }) => (name, secret),
        other => bail!("expected hello, got {other:?}"),
    };
    // Constant time: a wrong guess learns nothing about how close it was.
    let secret_ok = RoomSecret::from_hex(&secret).is_some_and(|s2| s2.ct_eq(&s.secret));
    if !secret_ok {
        return Err(Refused(WRONG_SECRET).into());
    }
    let wanted = validate_name(&wanted)?;

    let (tx, mut rx) = mpsc::channel(PEER_BUFFER);
    let (reply, assigned) = oneshot::channel();
    let join = Event::Join {
        conn: s.conn,
        remote: conn.remote_id(),
        wanted,
        tx,
        reply,
    };
    s.events.send(join).await?;
    let me = assigned.await?.map_err(Refused)?;
    drop(permit); // handshake over
    // Listed only once joined: rogue or half-open connections never show up.
    s.conns.add(Remote::Peer(me), conn.clone());

    let writer = async {
        while let Some(msg) = rx.recv().await {
            write_frame(&mut send, &msg).await?;
        }
        // Removed by the host (kicked, replaced, too slow): deliver what was queued (e.g.
        // the reason) before the connection closes.
        send.finish()?;
        let _ = timeout(FLUSH_TIMEOUT, send.stopped()).await;
        anyhow::Ok(())
    };
    let reader = async {
        while let Some(msg) = read_frame(&mut recv).await? {
            s.events.send(Event::Msg { conn: s.conn, msg }).await?;
        }
        anyhow::Ok(())
    };
    let result = tokio::select! {
        r = writer => r,
        r = reader => r,
    };
    let _ = s.events.send(Event::Left { conn: s.conn }).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SecretKey;
    use iroh::{RelayUrl, TransportAddr};

    #[test]
    fn internet_tickets_depend_only_on_the_key_and_the_relay() {
        let key = SecretKey::generate();
        let secret = RoomSecret::generate();
        let relay: RelayUrl = "https://euc1-1.relay.n0.iroh-canary.iroh.link./"
            .parse()
            .unwrap();
        let session = |ip: &str| {
            let ip = TransportAddr::Ip(ip.parse().unwrap());
            EndpointAddr::from_parts(key.public(), [TransportAddr::Relay(relay.clone()), ip])
        };
        let ticket = |ip, network| room_ticket(session(ip), network, secret.clone());
        let first = ticket("192.168.1.20:40000", Network::Internet);
        let second = ticket("10.0.0.7:51234", Network::Internet);
        assert_eq!(first.to_string(), second.to_string());
        assert_eq!(first.addr.addrs.len(), 1, "relay only");

        let local = ticket("127.0.0.1:40000", Network::Localhost);
        assert_eq!(
            local.addr.addrs.len(),
            2,
            "localhost tickets keep the direct address"
        );
    }

    fn peer(name: &str) -> PeerId {
        PeerId(name.into())
    }

    fn device() -> EndpointId {
        SecretKey::generate().public()
    }

    /// Joins `conn` as `name` from `remote`, with an outbox of `capacity` messages.
    fn join(
        room: &mut Room,
        conn: ConnId,
        remote: EndpointId,
        name: &str,
        capacity: usize,
    ) -> (Result<PeerId, &'static str>, mpsc::Receiver<Message>) {
        let (tx, rx) = mpsc::channel(capacity);
        let (reply, mut assigned) = oneshot::channel();
        room.join(conn, remote, name, tx, reply);
        (assigned.try_recv().unwrap(), rx)
    }

    fn room() -> (Room, LocalInbox) {
        let (local, local_rx) = LocalOutbox::new();
        (Room::new(peer("host"), local), local_rx)
    }

    /// Everything waiting for the host's UI, without waiting.
    fn drain(inbox: &LocalInbox) -> Vec<Message> {
        std::mem::take(&mut inbox.0.pending.lock().unwrap().0).into()
    }

    fn names(room: &Room) -> Vec<PeerId> {
        room.leader.peers().cloned().collect()
    }

    #[test]
    fn a_stale_leave_cannot_remove_a_newer_peer_with_the_same_name() {
        let (mut room, _local) = room();
        // ana's outbox holds one message: she is "too slow" at the next broadcast.
        let (ana, _ana_rx) = join(&mut room, 1, device(), "ana", 2);
        assert_eq!(ana, Ok(peer("ana")));
        let fx = room.msg(
            LOCAL,
            Message::Chat {
                from: peer("host"),
                text: "hi".into(),
            },
        );
        room.apply(fx);
        assert_eq!(names(&room), [peer("host")], "ana dropped as too slow");

        let (again, _rx) = join(&mut room, 2, device(), "ana", 64);
        assert_eq!(again, Ok(peer("ana")), "the name is free again");
        // ana's old connection task now reports that it ended.
        let fx = room.left(1);
        assert!(fx.is_empty());
        assert_eq!(names(&room), [peer("ana"), peer("host")]);
        // And its stray messages are ignored.
        assert!(room.msg(1, Message::Skip).is_empty());
    }

    #[test]
    fn one_device_holds_one_connection() {
        let (mut room, _local) = room();
        let phone = device();
        let (first, mut first_rx) = join(&mut room, 1, phone, "eve", 64);
        assert_eq!(first, Ok(peer("eve")));
        let (second, _rx) = join(&mut room, 2, phone, "eve", 64);
        assert_eq!(second, Ok(peer("eve")), "replaced, not eve-2");
        assert_eq!(names(&room), [peer("eve"), peer("host")]);
        // The old connection was told why, then its outbox closed.
        let mut got = Vec::new();
        while let Ok(msg) = first_rx.try_recv() {
            got.push(msg);
        }
        assert!(
            got.contains(&Message::Notice {
                text: REPLACED.into()
            }),
            "{got:?}"
        );
        assert!(first_rx.is_closed());
        assert!(
            room.left(1).is_empty(),
            "the old connection's leave is stale"
        );
    }

    #[test]
    fn the_hosts_own_link_is_never_dropped_for_being_slow() {
        let (mut room, local_rx) = room(); // the host's UI doesn't read for a while
        let (_, _ana_rx) = join(&mut room, 1, device(), "ana", 64);
        for i in 0..3 * PEER_BUFFER {
            let fx = room.msg(LOCAL, Message::Ping { sent_at: i as i64 });
            room.apply(fx);
        }
        assert_eq!(names(&room), [peer("ana"), peer("host")]);
        assert!(room.members.contains_key(&LOCAL));
        let pongs: Vec<i64> = drain(&local_rx)
            .into_iter()
            .filter_map(|m| match m {
                Message::Pong { sent_at, .. } => Some(sent_at),
                _ => None,
            })
            .collect();
        let expected: Vec<i64> = (0..3 * PEER_BUFFER as i64).collect();
        assert_eq!(pongs, expected, "every pong kept, in order");
    }

    #[test]
    fn the_hosts_own_outbox_keeps_only_the_latest_state() {
        use crabwave_core::protocol::QueueState;
        let (local, inbox) = LocalOutbox::new(); // the host's UI doesn't read for a while
        let queue = |v: u64| {
            Message::Queue(QueueState {
                version: v,
                ..Default::default()
            })
        };
        let roster = |n: usize| Message::Roster {
            peers: vec![peer(&format!("p{n}"))],
            host: peer("host"),
        };
        local.send(Message::Pause); // stands for any non-state message
        for i in 0..3 * PEER_BUFFER {
            local.send(queue(i as u64));
            local.send(roster(i));
            local.send(Message::Readiness {
                track: None,
                ready: vec![],
            });
        }
        local.send(Message::Resume);
        assert_eq!(local.len(), 5);
        let got = drain(&inbox);
        assert_eq!(got[0], Message::Pause);
        assert!(
            got.contains(&queue(3 * PEER_BUFFER as u64 - 1)),
            "latest queue kept"
        );
        assert!(
            got.contains(&roster(3 * PEER_BUFFER - 1)),
            "latest roster kept"
        );
        assert_eq!(got[4], Message::Resume);

        // Other messages keep their order, bounded: the oldest go first.
        for i in 0..LOCAL_EVENTS + 10 {
            local.send(Message::Pong {
                sent_at: i as i64,
                host_time: 0,
            });
        }
        let got = drain(&inbox);
        assert_eq!(got.len(), LOCAL_EVENTS);
        assert_eq!(
            got[0],
            Message::Pong {
                sent_at: 10,
                host_time: 0
            }
        );
    }

    #[tokio::test]
    async fn the_hosts_inbox_ends_after_the_room() {
        let (local, inbox) = LocalOutbox::new();
        local.send(Message::Pause);
        drop(local);
        assert_eq!(inbox.next().await, Some(Message::Pause));
        assert_eq!(inbox.next().await, None);
    }

    #[test]
    fn kicked_peers_are_cut_off_after_hearing_why() {
        let (mut room, _local) = room();
        let (_, mut bob_rx) = join(&mut room, 1, device(), "bob", 64);
        let fx = room.msg(1, Message::Kick { peer: peer("host") });
        room.apply(fx);
        assert_eq!(names(&room).len(), 2, "peers can't kick");

        let fx = room.msg(LOCAL, Message::Kick { peer: peer("bob") });
        room.apply(fx);
        assert_eq!(names(&room), [peer("host")]);
        let mut got = Vec::new();
        while let Ok(msg) = bob_rx.try_recv() {
            got.push(msg);
        }
        assert_eq!(
            got.last(),
            Some(&Message::Notice {
                text: crabwave_core::leader::KICKED.into()
            })
        );
        assert!(bob_rx.is_closed());
        assert!(room.left(1).is_empty());
    }
}
