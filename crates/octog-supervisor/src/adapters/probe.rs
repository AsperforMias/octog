// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! `Prober` over `reqwest` with `redirect::Policy::none()`: any `3xx` is reported as such and
//! never followed (RFC 0269 §3). The body is capped so a peer cannot make the Supervisor read
//! without bound.

use std::time::Duration;

use crate::contracts::{BoxFuture, PortError, Prober};
use crate::contracts::{HealthBody, HealthReport};

/// Largest `/healthz` body that is read; anything longer is treated as an invalid body.
const MAX_BODY_BYTES: usize = 16 * 1024;

/// HTTP prober; one client per Supervisor run.
#[derive(Debug, Clone)]
pub struct ReqwestProber {
    client: reqwest::Client,
}

impl ReqwestProber {
    /// Builds the client without redirect following.
    pub fn new() -> Result<Self, PortError> {
        // The probe goes to the configured bind address directly: no redirect is followed and
        // no proxy from the environment sits between the Supervisor and its own child.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| PortError::Transport)?;
        Ok(Self { client })
    }
}

impl Prober for ReqwestProber {
    fn health(
        &self,
        url: String,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<HealthReport, PortError>> {
        Box::pin(async move {
            let mut response = self
                .client
                .get(url)
                .timeout(timeout)
                .send()
                .await
                .map_err(classify)?;
            let status = response.status().as_u16();
            if (300..400).contains(&status) {
                return Ok(HealthReport::new(status, None));
            }
            let mut body = Vec::new();
            // At most the limit plus one byte is retained: that byte proves the body is too
            // large, so a valid JSON prefix followed by more data is never accepted.
            let mut exceeded = false;
            while let Some(chunk) = response.chunk().await.map_err(classify)? {
                if push_capped(&mut body, &chunk) {
                    exceeded = true;
                    break;
                }
            }
            let parsed = if exceeded {
                None
            } else {
                std::str::from_utf8(&body).ok().and_then(HealthBody::parse)
            };
            Ok(HealthReport::new(status, parsed))
        })
    }
}

/// Appends `chunk` to `body`, keeping at most `MAX_BODY_BYTES + 1` bytes in total so the
/// loop still reaches EOF for a body of exactly the limit. Returns `true` once the body is
/// proven larger than the limit; the retained prefix is then never parsed.
fn push_capped(body: &mut Vec<u8>, chunk: &[u8]) -> bool {
    let room = (MAX_BODY_BYTES + 1).saturating_sub(body.len());
    body.extend_from_slice(&chunk[..room.min(chunk.len())]);
    body.len() > MAX_BODY_BYTES
}

/// A refused connection is "nobody there"; everything else is a transport failure of some
/// process that holds the port.
fn classify(error: reqwest::Error) -> PortError {
    if error.is_timeout() {
        PortError::TimedOut
    } else if error.is_connect() {
        PortError::Refused
    } else {
        PortError::Transport
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_BODY_BYTES, push_capped};

    #[test]
    fn a_body_of_exactly_the_limit_is_kept_whole_and_not_flagged() {
        let mut body = Vec::new();
        let exact = vec![b' '; MAX_BODY_BYTES];
        assert!(!push_capped(&mut body, &exact));
        assert_eq!(body.len(), MAX_BODY_BYTES);
    }

    #[test]
    fn one_byte_over_the_limit_keeps_limit_plus_one_and_flags_the_body() {
        let mut body = Vec::new();
        let mut oversized = vec![b' '; MAX_BODY_BYTES + 7];
        oversized[0] = b'{';
        assert!(push_capped(&mut body, &oversized));
        assert_eq!(body.len(), MAX_BODY_BYTES + 1);
    }

    #[test]
    fn the_flag_survives_a_second_chunk_after_an_exact_limit_prefix() {
        let mut body = Vec::new();
        assert!(!push_capped(&mut body, &vec![b' '; MAX_BODY_BYTES]));
        assert!(push_capped(&mut body, b"X"));
        assert_eq!(body.len(), MAX_BODY_BYTES + 1);
    }
}
