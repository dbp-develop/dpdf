//! RFC 3161 timestamp queries and tokens.
//!
//! Transport-free by design: callers encode a request, send it through an explicitly
//! configured authority at the application boundary, and validate the returned DER response
//! before the token is attached to a CMS signature. [`respond`] is the TSA-side signer, used
//! by the deterministic test authority and by a locally configured stamping identity.

use crate::cms::SignedData;
use crate::der::{self, Tlv, tag};
use crate::keys::{DigestAlg, PrivateKey};
use crate::x509::Certificate;
use crate::{SignError, Time};

const TST_INFO: &str = "1.2.840.113549.1.9.16.1.4";
const MAX_RESPONSE: usize = 4 * 1024 * 1024;
const MAX_TOKEN: usize = 2 * 1024 * 1024;
const MAX_REQUEST: usize = 1024 * 1024;

/// RFC 3161 request data. `nonce` is optional but recommended for online requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimestampQuery {
    pub digest: DigestAlg,
    pub imprint: Vec<u8>,
    pub policy: Option<String>,
    pub nonce: Option<u64>,
    pub certificate_request: bool,
}

impl TimestampQuery {
    pub fn new(digest: DigestAlg, imprint: Vec<u8>) -> Result<Self, SignError> {
        if imprint.len() != digest.digest(&[&[]]).len() {
            return Err(SignError::Malformed("RFC 3161 imprint length does not match its digest algorithm".into()));
        }
        Ok(Self { digest, imprint, policy: None, nonce: None, certificate_request: true })
    }

    /// Encode a DER `TimeStampReq` (RFC 3161 §2.4.1).
    pub fn encode(&self) -> Result<Vec<u8>, SignError> {
        let alg = self.digest.algorithm();
        let imprint = der::seq(&[&alg, &der::octets(&self.imprint)]);
        let mut parts: Vec<Vec<u8>> = vec![der::int(1), imprint];
        if let Some(policy) = &self.policy {
            parts.push(der::try_oid(policy)?);
        }
        if let Some(nonce) = self.nonce {
            parts.push(der::int(nonce));
        }
        if self.certificate_request {
            parts.push(der::boolean(true));
        }
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        Ok(der::seq(&refs))
    }
}

/// A validated RFC 3161 time-stamp token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimestampToken {
    pub raw: Vec<u8>,
    pub digest: DigestAlg,
    pub imprint: Vec<u8>,
    pub policy: String,
    pub serial: Vec<u8>,
    pub gen_time: Time,
}

impl TimestampToken {
    /// The TSA's certificate, from the token's embedded certificates.
    pub fn signer_certificate(&self) -> Option<Certificate> {
        let token = SignedData::parse(&self.raw).ok()?;
        token.signer_certificate().cloned()
    }
}

/// A caller-supplied transport. The sign crate never creates sockets.
pub trait TimestampAuthority {
    fn timestamp(&self, request: &[u8]) -> Result<Vec<u8>, SignError>;
}

/// A configured timestamp server preference (name + URL). Transport stays with the caller;
/// this is only the saved list Acrobat keeps under Preferences ▸ Signatures ▸ Timestamp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    /// Display name (may be empty; the URL is then shown).
    pub name: String,
    /// `http://` or `https://` URL of an RFC 3161 Time-Stamp Protocol service.
    pub url: String,
}

impl Server {
    /// Cap on a preference name / URL so a hostile settings file cannot allocate freely.
    pub const MAX_NAME_CHARS: usize = 200;
    pub const MAX_URL_CHARS: usize = 2000;
    /// Cap on how many servers Preferences may remember.
    pub const MAX_SERVERS: usize = 32;

    /// Validate and normalise a preference entry. Empty names are allowed; the URL must be
    /// `http://` or `https://` with a host, and lengths are capped.
    pub fn new(name: impl Into<String>, url: impl Into<String>) -> Result<Self, SignError> {
        let name = name.into();
        let url = url.into().trim().to_string();
        if name.chars().count() > Self::MAX_NAME_CHARS {
            return Err(SignError::Malformed(format!("timestamp server name is longer than {} characters", Self::MAX_NAME_CHARS)));
        }
        validate_url(&url)?;
        Ok(Self { name, url })
    }

    /// Display label: the name if set, otherwise the URL.
    pub fn label(&self) -> &str {
        let trimmed = self.name.trim();
        if trimmed.is_empty() { &self.url } else { trimmed }
    }
}

/// Whether `url` is an allowed timestamp / revocation-fetch URL (`http`/`https` with a
/// non-empty public host). Credentials in the authority are refused (not stripped). Loopback,
/// RFC 1918, link-local, and cloud-metadata targets are refused to block SSRF.
pub fn validate_url(url: &str) -> Result<(), SignError> {
    if url.chars().count() > Server::MAX_URL_CHARS {
        return Err(SignError::Malformed(format!("timestamp server URL is longer than {} characters", Server::MAX_URL_CHARS)));
    }
    if url.contains('\n') || url.contains('\r') || url.contains(' ') {
        return Err(SignError::Malformed("timestamp server URL contains whitespace".into()));
    }
    let lower = url.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return Err(SignError::Malformed("timestamp server URL must start with http:// or https://".into()));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(SignError::Malformed("timestamp server URL has no host".into()));
    }
    // Refuse userinfo entirely — do not strip and continue (SSRF / credential-leak avoidance).
    if authority.contains('@') {
        return Err(SignError::Malformed("timestamp server URL must not contain credentials".into()));
    }
    // Percent-encoded hosts can hide blocked addresses; refuse rather than decode partially.
    if authority.contains('%') {
        return Err(SignError::Malformed("timestamp server URL host must not be percent-encoded".into()));
    }
    let host = host_from_authority(authority)?;
    if host.is_empty() {
        return Err(SignError::Malformed("timestamp server URL has no host".into()));
    }
    if is_blocked_fetch_host(host) {
        return Err(SignError::Malformed("timestamp server URL must not target a private, loopback, link-local, or metadata address".into()));
    }
    Ok(())
}

/// Host (no port) from an HTTP authority that has already been checked for `@` / `%`.
fn host_from_authority(authority: &str) -> Result<&str, SignError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| SignError::Malformed("timestamp server URL has no host".into()))?;
        Ok(&rest[..end])
    } else if let Some((host, port)) = authority.rsplit_once(':')
        && !host.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
    {
        Ok(host)
    } else if authority == ":" {
        Err(SignError::Malformed("timestamp server URL has no host".into()))
    } else {
        Ok(authority)
    }
}

/// Hosts that must never be contacted for TSA / OCSP / CRL fetches (SSRF).
///
/// Literal IPs (including non-canonical IPv4 forms OS resolvers accept) are classified here.
/// DNS names are not resolved in this crate — callers that open sockets must resolve, filter with
/// [`is_blocked_fetch_ip`], and pin the surviving addresses (see automation `HttpClient`).
fn is_blocked_fetch_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") || host == "metadata.google.internal" {
        return true;
    }
    if let Some(ip) = parse_literal_ip(&host) {
        return is_blocked_fetch_ip(ip);
    }
    // Ambiguous numeric hosts that look like IPs but failed to parse: fail closed.
    looks_like_numeric_ip(&host)
}

/// Parse a host that is a literal IP, including non-canonical IPv4 forms (`127.1`, `0x7f.0.0.1`,
/// `2130706433`, `0177.0.0.1`) that many OS resolvers accept but `IpAddr` rejects.
pub fn parse_literal_ip(host: &str) -> Option<std::net::IpAddr> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Some(ip);
    }
    parse_noncanonical_ipv4(host).map(std::net::IpAddr::V4)
}

fn looks_like_numeric_ip(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    // Pure digits / dots (and optional leading zeros): classic ambiguous IPv4.
    if host.chars().all(|c| c.is_ascii_digit() || c == '.') && host.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    // Hex / 0x-prefixed dotted forms.
    host.contains("0x") && host.chars().all(|c| c.is_ascii_hexdigit() || matches!(c, '.' | 'x' | 'X'))
}

fn parse_ipv4_part(part: &str) -> Option<u32> {
    if part.is_empty() {
        return None;
    }
    if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
        if hex.is_empty() || hex.len() > 8 {
            return None;
        }
        return u32::from_str_radix(hex, 16).ok();
    }
    // Leading 0 ⇒ octal (inet_aton), otherwise decimal.
    if part.starts_with('0') && part.len() > 1 {
        if !part.chars().all(|c| matches!(c, '0'..='7')) || part.len() > 11 {
            return None;
        }
        return u32::from_str_radix(part, 8).ok();
    }
    if !part.chars().all(|c| c.is_ascii_digit()) || part.len() > 10 {
        return None;
    }
    part.parse::<u32>().ok()
}

fn parse_noncanonical_ipv4(s: &str) -> Option<std::net::Ipv4Addr> {
    if s.is_empty() || s.contains([':', '%']) {
        return None;
    }
    // Letters other than x/X only appear inside 0x hex parts.
    if s.chars().any(|c| c.is_ascii_alphabetic() && c != 'x' && c != 'X') && !s.contains("0x") && !s.contains("0X") {
        return None;
    }
    if !s.chars().all(|c| c.is_ascii_hexdigit() || matches!(c, '.' | 'x' | 'X')) {
        return None;
    }
    let parts: Vec<&str> = s.split('.').collect();
    match parts.len() {
        1 => {
            let n = parse_ipv4_part(parts[0])?;
            Some(std::net::Ipv4Addr::from(n))
        }
        2 => {
            let a = parse_ipv4_part(parts[0])?;
            let b = parse_ipv4_part(parts[1])?;
            if a > 0xff || b > 0xff_ffff {
                return None;
            }
            Some(std::net::Ipv4Addr::new(a as u8, ((b >> 16) & 0xff) as u8, ((b >> 8) & 0xff) as u8, (b & 0xff) as u8))
        }
        3 => {
            let a = parse_ipv4_part(parts[0])?;
            let b = parse_ipv4_part(parts[1])?;
            let c = parse_ipv4_part(parts[2])?;
            if a > 0xff || b > 0xff || c > 0xffff {
                return None;
            }
            Some(std::net::Ipv4Addr::new(a as u8, b as u8, ((c >> 8) & 0xff) as u8, (c & 0xff) as u8))
        }
        4 => {
            let a = parse_ipv4_part(parts[0])?;
            let b = parse_ipv4_part(parts[1])?;
            let c = parse_ipv4_part(parts[2])?;
            let d = parse_ipv4_part(parts[3])?;
            if a > 0xff || b > 0xff || c > 0xff || d > 0xff {
                return None;
            }
            Some(std::net::Ipv4Addr::new(a as u8, b as u8, c as u8, d as u8))
        }
        _ => None,
    }
}

/// Whether `ip` must never be contacted for TSA / OCSP / CRL fetches (SSRF).
///
/// Covers loopback, RFC1918, link-local (incl. cloud IMDS), CGNAT `100.64.0.0/10` (incl. Alibaba
/// IMDS `100.100.100.200`), `0.0.0.0/8`, multicast, reserved `240.0.0.0/4`, unique-local /
/// link-local IPv6, and NAT64 `64:ff9b::/96` (plus IPv4-mapped forms of blocked v4 addresses).
pub fn is_blocked_fetch_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_blocked_fetch_ipv4(v4),
        std::net::IpAddr::V6(v6) => is_blocked_fetch_ipv6(v6),
    }
}

fn is_blocked_fetch_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        // 0.0.0.0/8 (this network / "current network").
        || o[0] == 0
        // CGNAT / shared address space 100.64.0.0/10 (includes Alibaba IMDS 100.100.100.200).
        || (o[0] == 100 && (64..=127).contains(&o[1]))
        // Reserved for future use 240.0.0.0/4.
        || o[0] >= 240
}

fn is_blocked_fetch_ipv6(v6: std::net::Ipv6Addr) -> bool {
    if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
        return true;
    }
    let segs = v6.segments();
    // Link-local fe80::/10 and unique-local fc00::/7.
    if (segs[0] & 0xffc0) == 0xfe80 || (segs[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Well-known NAT64 prefix 64:ff9b::/96 — treat as the embedded IPv4 (or block wholesale).
    if segs[0] == 0x64 && segs[1] == 0xff9b && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0 {
        let v4 = std::net::Ipv4Addr::new((segs[6] >> 8) as u8, (segs[6] & 0xff) as u8, (segs[7] >> 8) as u8, (segs[7] & 0xff) as u8);
        return is_blocked_fetch_ipv4(v4);
    }
    // IPv4-mapped / IPv4-compatible forms of blocked v4 addresses.
    if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
        return is_blocked_fetch_ipv4(v4);
    }
    false
}

/// Drop every resolved address that [`is_blocked_fetch_ip`] rejects. An empty result means the
/// caller must fail closed (no public address to connect to).
pub fn public_fetch_addrs(addrs: impl IntoIterator<Item = std::net::SocketAddr>) -> Vec<std::net::SocketAddr> {
    addrs.into_iter().filter(|a| !is_blocked_fetch_ip(a.ip())).collect()
}

/// Cap and validate a preference list: at most [`Server::MAX_SERVERS`] entries, each valid.
pub fn normalize_servers(servers: Vec<Server>) -> Result<Vec<Server>, SignError> {
    if servers.len() > Server::MAX_SERVERS {
        return Err(SignError::Malformed(format!("at most {} timestamp servers can be configured", Server::MAX_SERVERS)));
    }
    let mut out = Vec::with_capacity(servers.len());
    for s in servers {
        out.push(Server::new(s.name, s.url)?);
    }
    Ok(out)
}

/// The certificates carried inside a token's CMS (for trust anchoring at validation time).
pub fn token_certs(raw: &[u8]) -> Vec<Certificate> {
    SignedData::parse(raw).map(|sd| sd.certificates).unwrap_or_default()
}

fn bad(message: impl Into<String>) -> SignError {
    SignError::Malformed(format!("RFC 3161: {}", message.into()))
}

/// Decode a `TimeStampReq` as [`TimestampQuery::encode`] wrote it.
pub fn parse_request(bytes: &[u8]) -> Result<TimestampQuery, SignError> {
    if bytes.is_empty() || bytes.len() > MAX_REQUEST {
        return Err(bad("request is empty or exceeds the 1 MiB limit"));
    }
    let fields = Tlv::parse_all(bytes)?.expect(tag::SEQUENCE, "TimeStampReq")?.children()?;
    let mut it = fields.into_iter();
    let _version = it.next().ok_or_else(|| bad("missing version"))?.u64()?;
    let imprint = it.next().ok_or_else(|| bad("missing message imprint"))?.children()?;
    let alg_oid =
        imprint.first().ok_or_else(|| bad("missing imprint algorithm"))?.children()?.first().ok_or_else(|| bad("missing algorithm OID"))?.oid()?;
    let digest = DigestAlg::from_oid(&alg_oid).ok_or_else(|| bad("unsupported imprint digest algorithm"))?;
    let hash = imprint.get(1).ok_or_else(|| bad("missing imprint digest"))?.expect(tag::OCTET_STRING, "imprint digest")?.value.to_vec();
    let mut q = TimestampQuery::new(digest, hash)?;
    for f in it {
        match f.tag {
            tag::OID => q.policy = Some(f.oid()?),
            tag::INTEGER => q.nonce = Some(f.u64()?),
            tag::BOOLEAN => q.certificate_request = f.value.first() == Some(&0xFF),
            _ => {}
        }
    }
    Ok(q)
}

/// Parse and validate a token (a bare CMS `ContentInfo`): TSTInfo content, bounded size, the
/// TSA's CMS signature and its message digest — but not the imprint, which callers compare
/// against the signed data they hold.
pub fn parse_token(raw: &[u8]) -> Result<TimestampToken, SignError> {
    if raw.is_empty() || raw.len() > MAX_TOKEN {
        return Err(bad("token is empty or exceeds the 2 MiB limit"));
    }
    let token = SignedData::parse(raw)?;
    if token.signer.content_type.as_deref() != Some(TST_INFO) {
        return Err(bad("token content is not TSTInfo"));
    }
    let info = token.content.as_deref().ok_or_else(|| bad("token has no TSTInfo content"))?;
    let fields = Tlv::parse_all(info)?.expect(tag::SEQUENCE, "TSTInfo")?.children()?;
    let policy = fields.get(1).ok_or_else(|| bad("TSTInfo has no policy"))?.oid()?;
    let imprint_fields = fields.get(2).ok_or_else(|| bad("TSTInfo has no message imprint"))?.children()?;
    let alg_fields = imprint_fields.first().ok_or_else(|| bad("message imprint has no algorithm"))?.children()?;
    let digest = alg_fields
        .first()
        .ok_or_else(|| bad("message imprint has no digest algorithm"))?
        .oid()
        .and_then(|o| DigestAlg::from_oid(&o).ok_or_else(|| bad("unsupported imprint digest algorithm")))?;
    let imprint = imprint_fields
        .get(1)
        .ok_or_else(|| bad("message imprint has no digest"))?
        .expect(tag::OCTET_STRING, "message imprint digest")?
        .value
        .to_vec();
    let serial = fields.get(3).ok_or_else(|| bad("TSTInfo has no serial number"))?.uint_bytes().to_vec();
    let gen_time = fields.get(4).ok_or_else(|| bad("TSTInfo has no generation time"))?.time()?;
    // The signed messageDigest uses the SignerInfo's digest algorithm, which need not be the
    // imprint's (RFC 5652 §5.4).
    let content_digest = token.signer.digest.digest(&[info]);
    if token.signer.message_digest.as_deref() != Some(content_digest.as_slice()) {
        return Err(bad("token signed message digest does not match TSTInfo"));
    }
    let cert = token.signer_certificate().ok_or_else(|| bad("TSA certificate is missing"))?;
    // An algorithm that can't be checked stays `Unsupported` rather than reading as invalid.
    if !token.verify_signature(cert, &content_digest)? {
        return Err(bad("TSA signature is invalid"));
    }
    Ok(TimestampToken { raw: raw.to_vec(), digest, imprint, policy, serial, gen_time })
}

/// Parse and validate a `TimeStampResp`, including the CMS signature and message imprint.
pub fn parse_response(bytes: &[u8], query: &TimestampQuery) -> Result<TimestampToken, SignError> {
    if bytes.is_empty() || bytes.len() > MAX_RESPONSE {
        return Err(bad("response is empty or exceeds the 4 MiB limit"));
    }
    let fields = Tlv::parse_all(bytes)?.expect(tag::SEQUENCE, "TimeStampResp")?.children()?;
    let status_info = fields.first().ok_or_else(|| bad("missing status"))?.children()?;
    let status = status_info.first().ok_or_else(|| bad("missing status value"))?.u64()?;
    if status != 0 && status != 1 {
        return Err(bad(format!("TSA rejected the request (status {status})")));
    }
    let token = fields.get(1).ok_or_else(|| bad("granted response has no time-stamp token"))?;
    let token = parse_token(token.raw)?;
    if token.digest != query.digest || token.imprint != query.imprint {
        return Err(bad("message imprint does not match the requested digest"));
    }
    Ok(token)
}

/// The TSA side: sign a `TimeStampResp` for `query` at `gen_time`. Used by deterministic test
/// authorities and a locally configured stamping identity, never implied to be a remote TSA.
#[allow(clippy::too_many_arguments)]
pub fn respond(
    key: &PrivateKey,
    cert: &Certificate,
    chain: &[Certificate],
    alg: DigestAlg,
    query: &TimestampQuery,
    policy: &str,
    gen_time: Time,
    serial: u64,
) -> Result<Vec<u8>, SignError> {
    let mut info = vec![
        der::int(1),
        der::try_oid(policy)?,
        der::seq(&[&query.digest.algorithm(), &der::octets(&query.imprint)]),
        der::int(serial),
        gen_time.encode(),
    ];
    if let Some(nonce) = query.nonce {
        info.push(der::int(nonce));
    }
    let refs: Vec<&[u8]> = info.iter().map(Vec::as_slice).collect();
    let tst_info = der::seq(&refs);
    let token = crate::cms::sign_encapsulated(key, cert, chain, alg, TST_INFO, &tst_info)?;
    let status = der::seq(&[&der::int(0)]);
    Ok(der::seq(&[&status, &token]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trips_with_options() {
        let imprint = DigestAlg::Sha256.digest(&[b"document"]);
        let mut q = TimestampQuery::new(DigestAlg::Sha256, imprint.clone()).unwrap();
        q.policy = Some("1.2.3.4".into());
        q.nonce = Some(42);
        let encoded = q.encode().unwrap();
        let parsed = parse_request(&encoded).unwrap();
        assert_eq!(parsed, q);
        // The encoded fields themselves.
        let fields = Tlv::parse_all(&encoded).unwrap().children().unwrap();
        assert_eq!(fields[0].u64().unwrap(), 1);
        assert_eq!(fields[1].children().unwrap()[1].value, imprint.as_slice());
        assert_eq!(fields[2].oid().unwrap(), "1.2.3.4");
        assert_eq!(fields[3].u64().unwrap(), 42);
        assert_eq!(fields[4].value, &[0xff]);
    }

    #[test]
    fn rejects_oversized_response_before_parsing() {
        let q = TimestampQuery::new(DigestAlg::Sha256, vec![0; 32]).unwrap();
        assert!(parse_response(&vec![0; MAX_RESPONSE + 1], &q).is_err());
        assert!(parse_request(&vec![0; MAX_REQUEST + 1]).is_err());
    }

    #[test]
    fn timestamp_server_urls_must_be_http_with_a_host() {
        assert!(Server::new("FreeTSA", "https://freetsa.org/tsr").is_ok());
        assert!(Server::new("x", "ftp://example.com/tsa").is_err());
        assert!(Server::new("x", "https://").is_err());
        assert!(Server::new("x", "https://example.com/tsa\nHost: evil").is_err());
        assert!(normalize_servers(vec![Server { name: String::new(), url: "https://a.example/tsr".into() }]).is_ok());
        // Credentials in the authority are refused, never stripped.
        assert!(validate_url("https://user:pass@freetsa.org/tsr").is_err());
        assert!(validate_url("https://user@freetsa.org/tsr").is_err());
        // Loopback / RFC1918 / link-local / metadata are blocked (SSRF).
        assert!(validate_url("http://127.0.0.1:8080/tsa").is_err());
        assert!(validate_url("http://10.0.0.1/ocsp").is_err());
        assert!(validate_url("http://192.168.1.1/crl").is_err());
        assert!(validate_url("http://169.254.169.254/latest/meta-data/").is_err());
        assert!(validate_url("http://[::1]/tsa").is_err());
        assert!(validate_url("http://localhost/tsa").is_err());
        assert!(validate_url("http://metadata.google.internal/").is_err());
        // Non-canonical IPv4 forms OS resolvers accept.
        assert!(validate_url("http://127.1/tsa").is_err());
        assert!(validate_url("http://0x7f.0.0.1/tsa").is_err());
        assert!(validate_url("http://2130706433/tsa").is_err());
        assert!(validate_url("http://0177.0.0.1/tsa").is_err());
        // CGNAT / Alibaba IMDS.
        assert!(validate_url("http://100.100.100.200/").is_err());
        assert!(validate_url("http://100.64.0.1/").is_err());
    }

    #[test]
    fn blocked_fetch_ip_ranges_and_noncanonical_literals() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

        let blocked_v4 = [
            Ipv4Addr::new(127, 0, 0, 1),
            Ipv4Addr::new(10, 0, 0, 1),
            Ipv4Addr::new(172, 16, 0, 1),
            Ipv4Addr::new(192, 168, 0, 1),
            Ipv4Addr::new(169, 254, 169, 254),
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(100, 100, 100, 200),
            Ipv4Addr::new(0, 0, 0, 0),
            Ipv4Addr::new(0, 1, 2, 3),
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::new(240, 0, 0, 1),
            Ipv4Addr::BROADCAST,
        ];
        for ip in blocked_v4 {
            assert!(is_blocked_fetch_ip(IpAddr::V4(ip)), "{ip}");
        }
        assert!(!is_blocked_fetch_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_blocked_fetch_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));

        assert!(is_blocked_fetch_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_blocked_fetch_ip(IpAddr::V6("fe80::1".parse().unwrap())));
        assert!(is_blocked_fetch_ip(IpAddr::V6("fc00::1".parse().unwrap())));
        // NAT64 of 127.0.0.1
        assert!(is_blocked_fetch_ip(IpAddr::V6("64:ff9b::7f00:1".parse().unwrap())));
        // IPv4-mapped RFC1918
        assert!(is_blocked_fetch_ip(IpAddr::V6("::ffff:10.0.0.1".parse().unwrap())));
        assert!(!is_blocked_fetch_ip(IpAddr::V6("2001:4860:4860::8888".parse().unwrap())));

        assert_eq!(parse_literal_ip("127.1"), Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert_eq!(parse_literal_ip("0x7f.0.0.1"), Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert_eq!(parse_literal_ip("2130706433"), Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert_eq!(parse_literal_ip("0177.0.0.1"), Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(parse_literal_ip("freetsa.org").is_none());

        let mixed = vec![
            SocketAddr::from((Ipv4Addr::new(8, 8, 8, 8), 443)),
            SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), 443)),
            SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 80)),
        ];
        let public = public_fetch_addrs(mixed);
        assert_eq!(public.len(), 2);
        assert!(public.iter().all(|a| !is_blocked_fetch_ip(a.ip())));
        assert!(public_fetch_addrs([SocketAddr::from((Ipv4Addr::new(127, 0, 0, 1), 80))]).is_empty());
    }
}
