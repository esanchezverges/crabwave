//! Joiner side: connect with a ticket, handshake, then pump frames to and from the UI.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use crabwave_core::protocol::Message;
use iroh::endpoint::{ConnectionError, TransportErrorCode};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::frame::{read_frame, write_frame};
use crate::names::validate_name;
use crate::status::{Conns, Remote};
use crate::{ALPN, BUSY, Link, Network, Ticket, bind, close_reason};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const BUFFER: usize = 1024;

/// TLS alert 120 (`no_application_protocol`): the host doesn't speak our [`ALPN`].
fn is_alpn_mismatch(err: &(dyn std::error::Error + 'static)) -> bool {
    has_close_code(err, TransportErrorCode::crypto(120))
}

/// Whether the host closed the connection attempt with this transport error code.
fn has_close_code(err: &(dyn std::error::Error + 'static), code: TransportErrorCode) -> bool {
    std::iter::successors(Some(err), |e| e.source()).any(|e| {
        matches!(
            e.downcast_ref::<ConnectionError>(),
            Some(ConnectionError::ConnectionClosed(close)) if close.error_code == code
        )
    })
}

/// Joins the room behind `ticket` as `name` (the host may add a suffix; see [`Link::me`]).
/// Dropping the returned `Link` leaves the room.
pub async fn join(ticket: &Ticket, name: &str, network: Network) -> Result<Link> {
    let name = validate_name(name)?;
    let endpoint = bind(network, false, None).await?;
    let conn = match timeout(CONNECT_TIMEOUT, endpoint.connect(ticket.addr.clone(), ALPN)).await {
        Err(_) => bail!("timed out connecting to the host"),
        Ok(Err(e)) if is_alpn_mismatch(&e) => bail!(
            "the host runs an incompatible crabwave version (this one speaks {}); \
             use the same version as the host",
            String::from_utf8_lossy(ALPN)
        ),
        Ok(Err(e)) if has_close_code(&e, TransportErrorCode::CONNECTION_REFUSED) => {
            bail!("{BUSY}")
        }
        Ok(r) => r.context("could not connect to the host")?,
    };

    let handshake = async {
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .context("could not open a stream to the host")?;
        let secret = ticket.secret.to_hex();
        write_frame(&mut send, &Message::Hello { name, secret }).await?;
        let me = match timeout(HANDSHAKE_TIMEOUT, read_frame(&mut recv))
            .await
            .context("host did not answer")??
        {
            Some(Message::Welcome { you }) => you,
            None => bail!("host closed the connection (name rejected?)"),
            Some(other) => bail!("unexpected handshake reply: {other:?}"),
        };
        anyhow::Ok((send, recv, me))
    };
    let (mut send, mut recv, me) = match handshake.await {
        Ok(parts) => parts,
        // The host says why it turned us away (version, full room...): show that instead.
        Err(e) => match conn.close_reason().as_ref().and_then(close_reason) {
            Some(reason) => bail!("the host refused to let us in: {reason}"),
            None => return Err(e),
        },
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
