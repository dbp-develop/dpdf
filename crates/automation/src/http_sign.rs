//! Opt-in HTTP for timestamp authorities and online revocation (OCSP/CRL).
//!
//! The automation layer never fetches unless a tool is given an explicit URL (or `fetch: true`
//! for LTV). Bodies are size-capped; only `http://` and `https://` are accepted.

use std::time::Duration;

use pdfcraft_engine::sign::revocation::FetchTransport;
use pdfcraft_engine::sign::{self, SignError, TimestampAuthority};

/// Cap on a single TSA / OCSP / CRL response body (4 MiB, matching the sign crate's RFC 3161 cap).
const MAX_BODY: u64 = 4 * 1024 * 1024;

/// Shared HTTP client for signing network ops. Constructed only when a tool asks for a URL.
pub struct HttpClient {
    agent: ureq::Agent,
}

impl HttpClient {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(30))).build().new_agent();
        Self { agent }
    }

    fn check_url(url: &str) -> Result<(), SignError> {
        sign::timestamp::validate_url(url).map_err(|e| SignError::Network(e.to_string()))
    }

    fn read_body(response: &mut ureq::http::Response<ureq::Body>) -> Result<Vec<u8>, SignError> {
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(SignError::Network(format!("HTTP status {status}")));
        }
        response.body_mut().with_config().limit(MAX_BODY).read_to_vec().map_err(|e| SignError::Network(format!("unreadable response ({e})")))
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl FetchTransport for HttpClient {
    fn get(&self, url: &str) -> Result<Vec<u8>, SignError> {
        Self::check_url(url)?;
        let mut response = self
            .agent
            .get(url)
            .header("User-Agent", concat!("dpdf/", env!("CARGO_PKG_VERSION")))
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .map_err(|e| SignError::Network(format!("GET {url} failed ({e})")))?;
        Self::read_body(&mut response)
    }

    fn post(&self, url: &str, content_type: &str, body: &[u8]) -> Result<Vec<u8>, SignError> {
        Self::check_url(url)?;
        let mut response = self
            .agent
            .post(url)
            .header("Content-Type", content_type)
            .header("User-Agent", concat!("dpdf/", env!("CARGO_PKG_VERSION")))
            .config()
            .http_status_as_error(false)
            .build()
            .send(body)
            .map_err(|e| SignError::Network(format!("POST {url} failed ({e})")))?;
        Self::read_body(&mut response)
    }
}

/// RFC 3161 over HTTP: POST `application/timestamp-query`, read `application/timestamp-reply`.
pub struct HttpTimestampAuthority {
    client: HttpClient,
    url: String,
}

impl HttpTimestampAuthority {
    pub fn new(url: impl Into<String>) -> Result<Self, SignError> {
        let url = url.into();
        sign::timestamp::validate_url(&url)?;
        Ok(Self { client: HttpClient::new(), url })
    }
}

impl TimestampAuthority for HttpTimestampAuthority {
    fn timestamp(&self, request: &[u8]) -> Result<Vec<u8>, SignError> {
        // Return the full TimeStampResp; sign_with_timestamp / timestamp_document parse it.
        self.client.post(&self.url, "application/timestamp-query", request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_non_http_urls() {
        assert!(HttpTimestampAuthority::new("ftp://example.com/tsa").is_err());
        assert!(HttpClient::check_url("javascript:alert(1)").is_err());
    }
}
