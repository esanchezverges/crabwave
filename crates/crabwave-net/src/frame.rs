//! Length-prefixed JSON frames: `u32` big-endian length, then a JSON `Message`.

use std::io::ErrorKind;

use anyhow::{Context, Result, ensure};
use crabwave_core::protocol::Message;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest accepted frame body. Peers sending more are disconnected.
pub const MAX_FRAME: usize = 64 * 1024;

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, msg: &Message) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    ensure!(
        body.len() <= MAX_FRAME,
        "outgoing frame too large ({} bytes)",
        body.len()
    );
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await?;
    Ok(())
}

/// Reads one frame. `Ok(None)` means the peer closed the stream between frames.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Message>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len) as usize;
    ensure!(len <= MAX_FRAME, "incoming frame too large ({len} bytes)");
    let mut body = vec![0; len];
    r.read_exact(&mut body)
        .await
        .context("stream closed mid-frame")?;
    Ok(Some(
        serde_json::from_slice(&body).context("malformed message")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabwave_core::protocol::PeerId;

    #[tokio::test]
    async fn frames_roundtrip_and_eof_is_clean() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let chat = Message::Chat {
            from: PeerId("ana".into()),
            text: "hola 🦀".into(),
        };
        write_frame(&mut a, &chat).await.unwrap();
        write_frame(&mut a, &Message::Skip).await.unwrap();
        drop(a);
        assert_eq!(read_frame(&mut b).await.unwrap(), Some(chat));
        assert_eq!(read_frame(&mut b).await.unwrap(), Some(Message::Skip));
        assert_eq!(read_frame(&mut b).await.unwrap(), None);
    }

    #[tokio::test]
    async fn oversized_frames_are_rejected_before_reading_the_body() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&(1024u32 * 1024).to_be_bytes()).await.unwrap();
        let err = read_frame(&mut b).await.unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[tokio::test]
    async fn truncated_and_malformed_frames_are_errors() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&10u32.to_be_bytes()).await.unwrap();
        a.write_all(b"{\"ty").await.unwrap();
        drop(a);
        assert!(read_frame(&mut b).await.is_err());

        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&4u32.to_be_bytes()).await.unwrap();
        a.write_all(b"nope").await.unwrap();
        assert!(read_frame(&mut b).await.is_err());
    }
}
