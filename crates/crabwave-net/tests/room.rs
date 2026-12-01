//! Real rooms over localhost QUIC (`Network::Localhost`: no relay, no DNS).

use std::time::Duration;

use anyhow::{Context, Result};
use crabwave_core::protocol::{MAX_PEERS, Message, PeerId};
use crabwave_net::{
    ALPN, ConnStatus, Link, Network, OLD_ALPNS, Path, ROOM_FULL, Remote, SecretKey, Ticket,
    VERSION_MISMATCH, host, join,
};
use iroh::Endpoint;
use iroh::endpoint::presets;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

/// Receives until a message matches, skipping others (Queue, older Rosters...).
async fn expect(link: &mut Link, what: &str, pred: impl Fn(&Message) -> bool) -> Result<Message> {
    timeout(WAIT, async {
        loop {
            let msg = link.rx.recv().await.context("link closed")?;
            if pred(&msg) {
                return Ok(msg);
            }
        }
    })
    .await
    .with_context(|| format!("{} never received {what}", link.me.0))?
}

fn roster_of(n: usize) -> impl Fn(&Message) -> bool {
    move |m| matches!(m, Message::Roster { peers, .. } if peers.len() == n)
}

fn peer(name: &str) -> PeerId {
    PeerId(name.into())
}

#[tokio::test]
async fn chat_room_over_localhost() -> Result<()> {
    let (ticket, mut ana, room) = host("ana", Network::Localhost, None).await?;
    let ticket: Ticket = ticket.to_string().parse()?; // as if pasted from a terminal

    let mut ana2 = join(&ticket, "ana", Network::Localhost).await?;
    let mut ben = join(&ticket, " ben ", Network::Localhost).await?;
    assert_eq!(ana2.me, peer("ana-2"), "duplicate names get a suffix");
    assert_eq!(ben.me, peer("ben"), "names are trimmed");

    for link in [&mut ana, &mut ana2, &mut ben] {
        let roster = expect(link, "a 3-peer roster", roster_of(3)).await?;
        assert_eq!(
            roster,
            Message::Roster {
                peers: vec![peer("ana"), peer("ana-2"), peer("ben")],
                host: peer("ana"),
            }
        );
    }

    // ana-2 pretends to be the host; everyone must see the real sender.
    ana2.tx
        .send(Message::Chat {
            from: peer("ana"),
            text: "hola".into(),
        })
        .await?;
    for link in [&mut ana, &mut ana2, &mut ben] {
        let chat = expect(link, "the chat", |m| matches!(m, Message::Chat { .. })).await?;
        assert_eq!(
            chat,
            Message::Chat {
                from: peer("ana-2"),
                text: "hola".into()
            }
        );
    }

    ben.leave().await;
    for link in [&mut ana, &mut ana2] {
        expect(link, "ben leaving", roster_of(2)).await?;
    }

    room.shutdown().await;
    let closed = timeout(WAIT, ana2.rx.recv())
        .await
        .context("joiner not told the host left")?;
    assert_eq!(closed, None);
    Ok(())
}

#[tokio::test]
async fn misbehaving_connections_are_dropped_without_hurting_the_room() -> Result<()> {
    let (ticket, mut ana, room) = host("ana", Network::Localhost, None).await?;

    // A raw client whose first frame claims to be 1 MiB.
    let localhost: std::net::SocketAddr = "127.0.0.1:0".parse()?;
    let rogue = Endpoint::builder(presets::Minimal)
        .bind_addr(localhost)?
        .bind()
        .await?;
    let conn = rogue.connect(ticket.0.clone(), ALPN).await?;
    let (mut send, _recv) = conn.open_bi().await?;
    send.write_all(&(1024u32 * 1024).to_be_bytes()).await?;
    send.write_all(&[0; 1024]).await?;
    timeout(WAIT, conn.closed())
        .await
        .context("host should close the rogue connection")?;
    rogue.close().await;

    // A peer skipping the handshake is dropped too.
    let rogue = Endpoint::builder(presets::Minimal)
        .bind_addr(localhost)?
        .bind()
        .await?;
    let conn = rogue.connect(ticket.0.clone(), ALPN).await?;
    let (mut send, _recv) = conn.open_bi().await?;
    crabwave_net::write_frame(&mut send, &Message::Skip).await?;
    timeout(WAIT, conn.closed())
        .await
        .context("host should close a peer without hello")?;
    rogue.close().await;

    // The room still works and never saw either of them.
    let _ben = join(&ticket, "ben", Network::Localhost).await?;
    expect(&mut ana, "ben joining", roster_of(2)).await?;
    room.shutdown().await;
    Ok(())
}

/// Polls `link.connections()` until `ok` holds (iroh selects a path shortly after connecting).
async fn connections_until(
    link: &Link,
    ok: impl Fn(&[ConnStatus]) -> bool,
) -> Result<Vec<ConnStatus>> {
    timeout(WAIT, async {
        loop {
            let conns = link.connections();
            if ok(&conns) {
                return conns;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| format!("{}: {:?}", link.me.0, link.connections()))
}

fn direct_with_rtt(c: &ConnStatus) -> bool {
    // An unmeasured path reports QUIC's initial 333 ms estimate; localhost is far below.
    c.path == Path::Direct && c.rtt.is_some_and(|rtt| rtt < Duration::from_millis(100))
}

#[tokio::test]
async fn localhost_connections_are_direct_with_a_measured_rtt() -> Result<()> {
    let (ticket, mut ana, room) = host("ana", Network::Localhost, None).await?;
    assert_eq!(
        ana.connections(),
        vec![],
        "the host's own link is in-memory"
    );

    let ben = join(&ticket, "ben", Network::Localhost).await?;
    let cat = join(&ticket, "cat", Network::Localhost).await?;
    expect(&mut ana, "everyone joining", roster_of(3)).await?;

    for joiner in [&ben, &cat] {
        let conns = connections_until(joiner, |c| c.len() == 1 && direct_with_rtt(&c[0])).await?;
        assert_eq!(conns[0].peer, Remote::Host);
    }
    let conns = connections_until(&ana, |c| c.len() == 2 && c.iter().all(direct_with_rtt)).await?;
    let mut peers: Vec<_> = conns.into_iter().map(|c| c.peer).collect();
    peers.sort_by_key(|p| format!("{p:?}"));
    assert_eq!(
        peers,
        vec![Remote::Peer(peer("ben")), Remote::Peer(peer("cat"))]
    );

    // Leaving removes the entry on both sides.
    cat.leave().await;
    expect(&mut ana, "cat leaving", roster_of(2)).await?;
    let conns = connections_until(&ana, |c| c.len() == 1).await?;
    assert_eq!(conns[0].peer, Remote::Peer(peer("ben")));

    room.shutdown().await;
    connections_until(&ben, |c| c.is_empty()).await?;
    Ok(())
}

async fn raw_endpoint(alpns: Vec<Vec<u8>>) -> Result<Endpoint> {
    let localhost: std::net::SocketAddr = "127.0.0.1:0".parse()?;
    Ok(Endpoint::builder(presets::Minimal)
        .bind_addr(localhost)?
        .alpns(alpns)
        .bind()
        .await?)
}

#[tokio::test]
async fn the_same_key_keeps_the_same_host_identity() -> Result<()> {
    let key = SecretKey::generate();
    let (first, _, room) = host("ana", Network::Localhost, Some(key.clone())).await?;
    room.shutdown().await;
    let (second, _, room) = host("ana", Network::Localhost, Some(key.clone())).await?;
    room.shutdown().await;
    // Localhost tickets also carry the (random) port; internet ones are id + relay only,
    // so there the whole ticket is identical (unit test in `host`).
    assert_eq!(first.0.id, second.0.id);
    assert_eq!(first.0.id, key.public());

    let (other, _, room) = host("ana", Network::Localhost, None).await?;
    room.shutdown().await;
    assert_ne!(other.0.id, first.0.id, "no key: a one-off identity");
    Ok(())
}

#[tokio::test]
async fn old_clients_are_told_to_upgrade() -> Result<()> {
    let (ticket, _ana, room) = host("ana", Network::Localhost, None).await?;
    let old = raw_endpoint(vec![]).await?;
    let conn = old.connect(ticket.0.clone(), OLD_ALPNS[0]).await?;
    // What a 0.1 client does next: open a stream and say hello.
    let (mut send, mut recv) = conn.open_bi().await?;
    let hello = Message::Hello { name: "old".into() };
    let _ = crabwave_net::write_frame(&mut send, &hello).await;
    assert!(crabwave_net::read_frame(&mut recv).await.is_err());
    let reason = timeout(WAIT, conn.closed()).await?;
    assert!(
        format!("{reason}").contains(VERSION_MISMATCH),
        "0.1 clients print this error: {reason}"
    );
    old.close().await;
    room.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn joining_a_host_of_another_version_fails_clearly() -> Result<()> {
    // A future (or past) host that doesn't speak our protocol at all.
    let other = raw_endpoint(vec![b"crabwave/999".to_vec()]).await?;
    let ticket = Ticket(other.addr());
    let accept = tokio::spawn({
        let other = other.clone();
        async move {
            while let Some(incoming) = other.accept().await {
                let _ = incoming.await; // the TLS handshake, where ALPNs are compared
            }
        }
    });
    let err = match timeout(WAIT, join(&ticket, "ben", Network::Localhost)).await? {
        Ok(_) => panic!("joined a host of another version"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("incompatible crabwave version"), "{err}");
    accept.abort();
    other.close().await;
    Ok(())
}

#[tokio::test]
async fn a_full_room_turns_joiners_away_with_a_reason() -> Result<()> {
    let (ticket, mut ana, room) = host("ana", Network::Localhost, None).await?;
    let mut joined = Vec::new();
    for i in 1..MAX_PEERS {
        joined.push(join(&ticket, &format!("p{i}"), Network::Localhost).await?);
    }
    expect(&mut ana, "a full room", roster_of(MAX_PEERS)).await?;
    let err = match join(&ticket, "late", Network::Localhost).await {
        Ok(_) => panic!("joined a full room"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains(ROOM_FULL), "{err}");

    // Once someone leaves there is room again.
    joined.pop().unwrap().leave().await;
    expect(&mut ana, "someone leaving", roster_of(MAX_PEERS - 1)).await?;
    let late = join(&ticket, "late", Network::Localhost).await?;
    assert_eq!(late.me, peer("late"));
    room.shutdown().await;
    Ok(())
}

/// Over the internet (n0 relays and DNS): a ticket whose relay is out of date, or that has
/// no relay at all, still finds the host through address lookup (pkarr/DNS by endpoint id).
#[tokio::test]
#[ignore = "network: n0 relays and dns.iroh.link"]
async fn old_internet_tickets_find_the_host_by_lookup() -> Result<()> {
    let key = SecretKey::generate();
    let (ticket, mut ana, room) = host("ana", Network::Internet, Some(key.clone())).await?;
    let current = ticket
        .0
        .relay_urls()
        .next()
        .context("host has no relay")?
        .clone();
    let other = if current.to_string().contains("use1") {
        "https://euc1-1.relay.n0.iroh.link./"
    } else {
        "https://use1-1.relay.n0.iroh.link./"
    };
    let stale = Ticket(iroh::EndpointAddr::from_parts(
        key.public(),
        [iroh::TransportAddr::Relay(other.parse()?)],
    ));
    let id_only = Ticket(iroh::EndpointAddr::from_parts(key.public(), []));
    for (i, ticket) in [stale, id_only].iter().enumerate() {
        let name = format!("ben{i}");
        let link = timeout(
            Duration::from_secs(30),
            join(ticket, &name, Network::Internet),
        )
        .await
        .with_context(|| format!("{name} timed out"))??;
        expect(&mut ana, "the joiner", roster_of(2)).await?;
        link.leave().await;
        expect(&mut ana, "the joiner leaving", roster_of(1)).await?;
    }
    room.shutdown().await;
    Ok(())
}
