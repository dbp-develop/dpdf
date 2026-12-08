//! Opt-in HTTP for timestamp authorities and online revocation (OCSP/CRL).
//!
//! The automation layer never fetches unless a tool is given an explicit URL (or `fetch: true`
//! for LTV). Bodies are size-capped; only `http://` and `https://` are accepted. Redirects are
//! disabled. Host strings are checked with [`sign::timestamp::validate_url`]; DNS answers are
//! resolved through a [`SafeResolver`] that drops private / loopback / link-local / metadata /
//! CGNAT addresses and pins the surviving socket list for that connection (DNS rebinding cannot
//! flip the connect target after the check). HTTPS uses the OS trust store.

use std::fmt;
use std::time::Duration;

use pdfcraft_engine::sign::revocation::FetchTransport;
use pdfcraft_engine::sign::{self, SignError, TimestampAuthority};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

/// Cap on a single TSA / OCSP / CRL response body (4 MiB, matching the sign crate's RFC 3161 cap).
const MAX_BODY: u64 = 4 * 1024 * 1024;

/// Shared HTTP client for signing network ops. Constructed only when a tool asks for a URL.
pub struct HttpClient {
    agent: ureq::Agent,
}

/// Resolves via the OS, then keeps only public addresses. Empty after filtering ⇒ fail closed.
#[derive(Default)]
struct SafeResolver {
    inner: DefaultResolver,
}

impl Resolver for SafeResolver {
    fn resolve(&self, uri: &ureq::http::Uri, config: &ureq::config::Config, timeout: NextTimeout) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let resolved = self.inner.resolve(uri, config, timeout)?;
        let mut out = self.empty();
        for addr in &resolved {
            if sign::timestamp::is_blocked_fetch_ip(addr.ip()) {
                continue;
            }
            // ArrayVec is fixed-size; stop once full (still have at least one public addr).
            if out.try_push(*addr).is_err() {
                break;
            }
        }
        if out.is_empty() {
            // Fail closed: every answer was private/metadata, or resolution returned nothing useful.
            Err(ureq::Error::HostNotFound)
        } else {
            Ok(out)
        }
    }
}

impl fmt::Debug for SafeResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SafeResolver").finish()
    }
}

impl HttpClient {
    /// Build a client with OS TLS roots, redirects/proxy disabled, and a resolve-and-pin SSRF
    /// filter. Fails clearly when the system has no trusted roots — never panics inside ureq.
    pub fn new() -> Result<Self, SignError> {
        let roots = os_roots()?;
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            // Do not follow redirects: Location targets would bypass the pre-request host check.
            .max_redirects(0)
            // Env proxies must not reintroduce private targets.
            .proxy(None)
            .tls_config(ureq::tls::TlsConfig::builder().root_certs(roots).build())
            .build();
        let agent = ureq::Agent::with_parts(config, DefaultConnector::default(), SafeResolver::default());
        Ok(Self { agent })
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

/// The certificate authorities the operating system trusts (same approach as Help ▸ Check for updates).
fn os_roots() -> Result<ureq::tls::RootCerts, SignError> {
    let found = rustls_native_certs::load_native_certs();
    let certs: Vec<ureq::tls::Certificate<'static>> = found.certs.iter().map(|c| ureq::tls::Certificate::from_der(c.as_ref()).to_owned()).collect();
    if certs.is_empty() {
        return Err(SignError::Network("no trusted certificates found on this system (cannot verify HTTPS for timestamp / LTV)".into()));
    }
    Ok(ureq::tls::RootCerts::new_with_certs(&certs))
}

impl Default for HttpClient {
    fn default() -> Self {
        // Prefer a client that fails HTTPS with a clear network error over panicking later.
        Self::new().unwrap_or_else(|_| {
            let config = ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(30)))
                .max_redirects(0)
                .proxy(None)
                .tls_config(ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::new_with_certs(&[])).build())
                .build();
            let agent = ureq::Agent::with_parts(config, DefaultConnector::default(), SafeResolver::default());
            Self { agent }
        })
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
            .map_err(|e| SignError::Network(format!("GET failed ({e})")))?;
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
            .map_err(|e| SignError::Network(format!("POST failed ({e})")))?;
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
        Ok(Self { client: HttpClient::new()?, url })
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
    use std::net::{Ipv4Addr, SocketAddr};

    #[test]
    fn refuses_non_http_and_private_urls() {
        assert!(HttpTimestampAuthority::new("ftp://example.com/tsa").is_err());
        assert!(HttpClient::check_url("javascript:alert(1)").is_err());
        assert!(HttpClient::check_url("http://127.0.0.1/ocsp").is_err());
        assert!(HttpClient::check_url("http://169.254.169.254/").is_err());
        assert!(HttpClient::check_url("http://100.100.100.200/").is_err());
        assert!(HttpClient::check_url("http://127.1/ocsp").is_err());
        assert!(HttpClient::check_url("http://0x7f.0.0.1/ocsp").is_err());
        assert!(HttpClient::check_url("https://user:pass@example.com/tsa").is_err());
        assert!(HttpClient::check_url("https://freetsa.org/tsr").is_ok());
    }

    #[test]
    fn safe_resolver_drops_private_addrs() {
        // Mirror SafeResolver filtering without live DNS.
        let addrs = [
            SocketAddr::from((Ipv4Addr::new(8, 8, 8, 8), 443)),
            SocketAddr::from((Ipv4Addr::new(169, 254, 169, 254), 80)),
            SocketAddr::from((Ipv4Addr::new(100, 100, 100, 200), 80)),
            SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), 80)),
        ];
        let kept = sign::timestamp::public_fetch_addrs(addrs);
        assert_eq!(kept, vec![SocketAddr::from((Ipv4Addr::new(8, 8, 8, 8), 443))]);
        assert!(sign::timestamp::public_fetch_addrs([SocketAddr::from((Ipv4Addr::LOCALHOST, 80))]).is_empty());
    }

    #[test]
    fn builds_without_panicking() {
        // OS roots may or may not be present in CI; construction must never panic.
        let _ = HttpClient::new();
        let _ = HttpClient::default();
    }
}
