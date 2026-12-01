//! Real rooms over localhost QUIC (`Network::Localhost`: no relay, no DNS).

use std::time::Duration;

use anyhow::{Context, Result};
use crabwave_core::protocol::{Message, PeerId};
use crabwave_net::{ALPN, ConnStatus, Link, Network, Path, Remote, Ticket, host, join};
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
    move |m| matches!(m, Message::Roster { peers } if peers.len() == n)
}

fn peer(name: &str) -> PeerId {
    PeerId(name.into())
}

#[tokio::test]
async fn chat_room_over_localhost() -> Result<()> {
    let (ticket, mut ana, room) = host("ana", Network::Localhost).await?;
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
                peers: vec![peer("ana"), peer("ana-2"), peer("ben")]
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
    let (ticket, mut ana, room) = host("ana", Network::Localhost).await?;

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
    let (ticket, mut ana, room) = host("ana", Network::Localhost).await?;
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
