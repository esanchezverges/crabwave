//! Real rooms over localhost QUIC (`Network::Localhost`: no relay, no DNS).

use std::time::Duration;

use anyhow::{Context, Result};
use crabwave_core::protocol::{Message, PeerId};
use crabwave_net::{ALPN, Link, Network, Ticket, host, join};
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
