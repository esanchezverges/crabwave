//! Room tickets: where the host is (iroh address: id, relay URL, direct addresses) and the
//! room secret, as `cw2<base64url json>`.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Error, Result, bail};
use data_encoding::BASE64URL_NOPAD;
use iroh::EndpointAddr;
use serde::Deserialize;
use serde_json::json;

use crate::key::RoomSecret;

const PREFIX: &str = "cw2";
/// Tickets of crabwave 0.1 (address only, no secret).
const OLD_PREFIX: &str = "cw1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub addr: EndpointAddr,
    pub secret: RoomSecret,
}

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let body = json!({ "addr": self.addr, "secret": self.secret.to_hex() });
        let json = serde_json::to_vec(&body).map_err(|_| fmt::Error)?;
        write!(f, "{PREFIX}{}", BASE64URL_NOPAD.encode(&json))
    }
}

impl FromStr for Ticket {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.starts_with(OLD_PREFIX) {
            bail!("this ticket is from crabwave 0.1; ask the host for a new one");
        }
        let body = s
            .strip_prefix(PREFIX)
            .context("not a crabwave ticket (it should start with cw2)")?;
        let json = BASE64URL_NOPAD
            .decode(body.as_bytes())
            .context("ticket is damaged (bad base64)")?;
        // Typed: any other JSON shape is an error, never a panic.
        #[derive(Deserialize)]
        struct Body {
            addr: EndpointAddr,
            secret: String,
        }
        let damaged = || "ticket is damaged (bad contents)";
        let body: Body = serde_json::from_slice(&json).with_context(damaged)?;
        let secret = RoomSecret::from_hex(&body.secret).with_context(damaged)?;
        Ok(Self {
            addr: body.addr,
            secret,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Network, bind};

    #[tokio::test]
    async fn tickets_roundtrip() {
        let endpoint = bind(Network::Localhost, true, None).await.unwrap();
        let ticket = Ticket {
            addr: endpoint.addr(),
            secret: RoomSecret::generate(),
        };
        let text = ticket.to_string();
        assert!(text.starts_with("cw2"));
        assert_eq!(text.parse::<Ticket>().unwrap(), ticket);
        assert!("hello".parse::<Ticket>().is_err());
        assert!("cw2!!!".parse::<Ticket>().is_err());
        let no_secret = format!(
            "cw2{}",
            BASE64URL_NOPAD
                .encode(&serde_json::to_vec(&json!({ "addr": endpoint.addr() })).unwrap())
        );
        assert!(no_secret.parse::<Ticket>().is_err());
        // Any JSON that isn't the ticket object is an error, not a panic.
        for body in [
            "[]",
            "1",
            "\"x\"",
            "null",
            "{}",
            "{\"addr\":[],\"secret\":1}",
        ] {
            let text = format!("cw2{}", BASE64URL_NOPAD.encode(body.as_bytes()));
            let err = text.parse::<Ticket>().unwrap_err().to_string();
            assert!(err.contains("damaged"), "{body}: {err}");
        }
        let old = "cw1eyJpZCI6ImFiYyJ9"
            .parse::<Ticket>()
            .unwrap_err()
            .to_string();
        assert!(old.contains("crabwave 0.1"), "{old}");
        endpoint.close().await;
    }
}
