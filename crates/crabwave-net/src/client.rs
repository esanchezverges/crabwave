//! Joiner side: connect with a ticket, handshake, then pump frames to and from the UI.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use crabwave_core::protocol::Message;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::frame::{read_frame, write_frame};
use crate::names::validate_name;
use crate::status::{Conns, Remote};
use crate::{ALPN, Link, Network, Ticket, bind};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const BUFFER: usize = 1024;

/// Joins the room behind `ticket` as `name` (the host may add a suffix; see [`Link::me`]).
/// Dropping the returned `Link` leaves the room.
pub async fn join(ticket: &Ticket, name: &str, network: Network) -> Result<Link> {
    let name = validate_name(name)?;
    let endpoint = bind(network, false).await?;
    let conn = timeout(CONNECT_TIMEOUT, endpoint.connect(ticket.0.clone(), ALPN))
        .await
        .context("timed out connecting to the host")?
        .context("could not connect to the host")?;

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .context("could not open a stream to the host")?;
    write_frame(&mut send, &Message::Hello { name }).await?;
    let me = match timeout(HANDSHAKE_TIMEOUT, read_frame(&mut recv))
        .await
        .context("host did not answer")??
    {
        Some(Message::Welcome { you }) => you,
        None => bail!("host closed the connection (name rejected?)"),
        Some(other) => bail!("unexpected handshake reply: {other:?}"),
    };

    let conns = Conns::default();
    conns.add(Remote::Host, conn.clone());
    let task_conns = conns.clone();
    let (to_ui, ui_rx) = mpsc::channel(BUFFER);
    let (ui_tx, mut from_ui) = mpsc::channel::<Message>(BUFFER);
    let task = tokio::spawn(async move {
        let writer = async {
            while let Some(msg) = from_ui.recv().await {
                write_frame(&mut send, &msg).await?;
            }
            send.finish()?;
            anyhow::Ok(())
        };
        let reader = async {
            while let Some(msg) = read_frame(&mut recv).await? {
                if to_ui.send(msg).await.is_err() {
                    break;
                }
            }
            anyhow::Ok(())
        };
        let _ = tokio::select! {
            r = writer => r,
            r = reader => r,
        };
        conn.close(0u32.into(), b"bye");
        task_conns.remove(&conn);
        endpoint.close().await;
    });

    Ok(Link {
        me,
        tx: ui_tx,
        rx: ui_rx,
        task: Some(task),
        conns,
    })
}
