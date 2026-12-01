//! Room tickets: the host's iroh address (id, direct addresses, relay URL) as `cw1<base64url json>`.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Error, Result};
use data_encoding::BASE64URL_NOPAD;
use iroh::EndpointAddr;

const PREFIX: &str = "cw1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket(pub EndpointAddr);

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let json = serde_json::to_vec(&self.0).map_err(|_| fmt::Error)?;
        write!(f, "{PREFIX}{}", BASE64URL_NOPAD.encode(&json))
    }
}

impl FromStr for Ticket {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let body = s
            .trim()
            .strip_prefix(PREFIX)
            .context("not a crabwave ticket (it should start with cw1)")?;
        let json = BASE64URL_NOPAD
            .decode(body.as_bytes())
            .context("ticket is damaged (bad base64)")?;
        Ok(Self(
            serde_json::from_slice(&json).context("ticket is damaged (bad contents)")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Network, bind};

    #[tokio::test]
    async fn tickets_roundtrip() {
        let endpoint = bind(Network::Localhost, true, None).await.unwrap();
        let ticket = Ticket(endpoint.addr());
        let text = ticket.to_string();
        assert!(text.starts_with("cw1"));
        assert_eq!(text.parse::<Ticket>().unwrap(), ticket);
        assert!("hello".parse::<Ticket>().is_err());
        assert!("cw1!!!".parse::<Ticket>().is_err());
        endpoint.close().await;
    }
}
