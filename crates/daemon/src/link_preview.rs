//! Strict sender-side-only IP-safe OpenGraph link preview helper.
//!
//! Privacy & SSRF invariants:
//! - Only invoked explicitly by the message sender (`DaemonRequest::GenerateLinkPreview`);
//!   message receivers NEVER fetch remote URLs.
//! - Permits `http://` and `https://` schemes ONLY (rejects `file://`, `javascript:`, `data:`, etc.).
//! - Strictly blocks loopback, RFC 1918 private, link-local / cloud IMDS (`169.254.0.0/16`),
//!   unspecified (`0.0.0.0/8`, `::`), IPv6 ULA (`fc00::/7`), IPv6 link-local (`fe80::/10`),
//!   IPv4-mapped IPv6 private ranges, `localhost`, and `*.local` hosts both pre-DNS and post-DNS.
//! - Caps response body reads at 128 KiB, enforces a 3-second timeout, forbids redirects,
//!   and NEVER produces SVG thumbnails (`thumb_data_url` is always `None`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};
use truongchat_protocol::LinkPreview;

/// Maximum response bytes read when extracting OpenGraph metadata (128 KiB).
pub const MAX_PREVIEW_FETCH_BYTES: usize = 128 * 1024;

/// Maximum wall-clock time permitted for DNS resolution + HTTP fetch (3 seconds).
pub const PREVIEW_FETCH_TIMEOUT: Duration = Duration::from_secs(3);

const MAX_TITLE_CHARS: usize = 200;
const MAX_DESC_CHARS: usize = 400;
const MAX_SITE_CHARS: usize = 100;

/// Errors returned while validating or fetching a sender-side link preview.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum LinkPreviewError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("URL blocked by SSRF policy: {0}")]
    SsrfBlocked(String),
    #[error("failed to fetch preview: {0}")]
    FetchFailed(String),
}

/// Validated `http://` or `https://` target components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPreviewUrl {
    pub scheme: UrlScheme,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
    pub normalized_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlScheme {
    Http,
    Https,
}

/// Parses and validates a candidate preview URL without performing network I/O.
///
/// Enforces `http://` or `https://` scheme, rejects embedded credentials and control chars,
/// and rejects blocked local hostnames (`localhost`, `*.local`) and non-public IP literals.
pub fn validate_preview_url(raw_url: &str) -> Result<ParsedPreviewUrl, LinkPreviewError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(LinkPreviewError::InvalidUrl("URL cannot be empty".into()));
    }
    if trimmed.len() > 2048 {
        return Err(LinkPreviewError::InvalidUrl(
            "URL exceeds 2048 bytes".into(),
        ));
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(LinkPreviewError::InvalidUrl(
            "URL contains whitespace or control characters".into(),
        ));
    }

    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (UrlScheme::Https, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (UrlScheme::Http, r)
    } else {
        return Err(LinkPreviewError::InvalidUrl(
            "Only http:// and https:// schemes are permitted".into(),
        ));
    };

    // Strip fragment (`#...`), then split authority from path/query.
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (authority, path_and_query) = match without_fragment.find(['/', '?']) {
        Some(idx) => {
            let (auth, tail) = without_fragment.split_at(idx);
            let pq = if tail.starts_with('/') {
                tail.to_owned()
            } else {
                format!("/{tail}")
            };
            (auth, pq)
        }
        None => (without_fragment, "/".to_owned()),
    };

    if authority.is_empty() {
        return Err(LinkPreviewError::InvalidUrl("URL is missing a host".into()));
    }
    if authority.contains('@') {
        return Err(LinkPreviewError::InvalidUrl(
            "Embedded credentials in URL are not allowed".into(),
        ));
    }

    let default_port = match scheme {
        UrlScheme::Http => 80,
        UrlScheme::Https => 443,
    };

    let (host_raw, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((ipv6_host, after)) = bracketed.split_once(']') else {
            return Err(LinkPreviewError::InvalidUrl(
                "Malformed IPv6 host brackets".into(),
            ));
        };
        let port = if after.is_empty() {
            default_port
        } else if let Some(port_str) = after.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| LinkPreviewError::InvalidUrl("Invalid port number".into()))?
        } else {
            return Err(LinkPreviewError::InvalidUrl(
                "Unexpected characters after IPv6 host".into(),
            ));
        };
        (ipv6_host, port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return Err(LinkPreviewError::InvalidUrl(
                "Unbracketed IPv6 literal is invalid".into(),
            ));
        }
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| LinkPreviewError::InvalidUrl("Invalid port number".into()))?;
        (h, port)
    } else {
        (authority, default_port)
    };

    let host = host_raw.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return Err(LinkPreviewError::InvalidUrl("Empty host name".into()));
    }

    check_host_ssrf(&host)?;

    Ok(ParsedPreviewUrl {
        scheme,
        host,
        port,
        path_and_query,
        normalized_url: trimmed.to_owned(),
    })
}

/// Checks whether a hostname or IP literal is blocked by our SSRF policy.
pub fn check_host_ssrf(host: &str) -> Result<(), LinkPreviewError> {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return Err(LinkPreviewError::InvalidUrl("Empty host".into()));
    }
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "local"
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".home.arpa")
    {
        return Err(LinkPreviewError::SsrfBlocked(format!(
            "Local host '{lower}' is blocked"
        )));
    }

    if let Ok(ip) = lower.parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            return Err(LinkPreviewError::SsrfBlocked(format!(
                "Non-public IP address '{ip}' is blocked"
            )));
        }
        return Ok(());
    }

    // Reject alternate numeric IPv4 encodings (e.g., decimal `2130706433` or hex `0x7f000001`)
    // that OS resolvers may interpret as loopback/private addresses.
    if is_ambiguous_numeric_host(&lower) {
        return Err(LinkPreviewError::SsrfBlocked(format!(
            "Ambiguous numeric host '{lower}' is blocked"
        )));
    }

    Ok(())
}

/// Returns `true` if `ip` belongs to any loopback, private, link-local, unspecified,
/// ULA, CGNAT, multicast, broadcast, or reserved non-public address range.
#[must_use]
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

#[must_use]
fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _d] = ip.octets();
    // 0.0.0.0/8 (unspecified / "this network")
    if a == 0 {
        return true;
    }
    // 10.0.0.0/8 (RFC 1918 private)
    if a == 10 {
        return true;
    }
    // 100.64.0.0/10 (RFC 6598 CGNAT / shared address space)
    if a == 100 && (b & 0xc0) == 64 {
        return true;
    }
    // 127.0.0.0/8 (loopback)
    if a == 127 {
        return true;
    }
    // 169.254.0.0/16 (link-local & cloud metadata IMDS 169.254.169.254)
    if a == 169 && b == 254 {
        return true;
    }
    // 172.16.0.0/12 (RFC 1918 private)
    if a == 172 && (16..=31).contains(&b) {
        return true;
    }
    // 192.0.0.0/24 (IETF protocol assignments) & 192.0.2.0/24 (TEST-NET-1)
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return true;
    }
    // 192.168.0.0/16 (RFC 1918 private)
    if a == 192 && b == 168 {
        return true;
    }
    // 198.18.0.0/15 (benchmarking) & 198.51.100.0/24 (TEST-NET-2)
    if a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)) {
        return true;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if a == 203 && b == 0 && c == 113 {
        return true;
    }
    // 224.0.0.0/4 (multicast) and 240.0.0.0/4 (reserved + broadcast 255.255.255.255)
    if a >= 224 {
        return true;
    }
    false
}

#[must_use]
fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return true;
    }
    // IPv4-mapped (`::ffff:a.b.c.d`) or deprecated IPv4-compatible (`::a.b.c.d`).
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(mapped);
    }
    if let Some(compat) = ip.to_ipv4() {
        return is_blocked_ipv4(compat);
    }
    let segs = ip.segments();
    // fc00::/7 (Unique Local Addresses)
    if (segs[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // fe80::/10 (link-local) and fec0::/10 (deprecated site-local)
    if (segs[0] & 0xffc0) == 0xfe80 || (segs[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // 2001:db8::/32 (documentation)
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return true;
    }
    false
}

fn is_ambiguous_numeric_host(host: &str) -> bool {
    // Reject single-token integer/hex/octal hosts (e.g. `2130706433`, `0x7f000001`) or
    // multi-label all-numeric hosts that didn't parse as canonical dotted-decimal IPv4
    // (e.g. `0177.0.0.1`, `127.1`).
    let labels: Vec<&str> = host.split('.').collect();
    if labels.is_empty() {
        return true;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && (label.chars().all(|c| c.is_ascii_digit())
                || label.strip_prefix("0x").is_some_and(|hex| {
                    !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())
                }))
    })
}

/// Resolves `parsed.host` and verifies EVERY resolved IP is strictly public (SSRF-safe).
async fn resolve_public_addr(parsed: &ParsedPreviewUrl) -> Result<SocketAddr, LinkPreviewError> {
    let lookup_fut = lookup_host((parsed.host.as_str(), parsed.port));
    let addrs = tokio::time::timeout(PREVIEW_FETCH_TIMEOUT, lookup_fut)
        .await
        .map_err(|_| LinkPreviewError::FetchFailed("DNS resolution timed out".into()))?
        .map_err(|err| LinkPreviewError::FetchFailed(format!("DNS lookup failed: {err}")))?;

    let mut chosen: Option<SocketAddr> = None;
    for addr in addrs {
        if is_blocked_ip(addr.ip()) {
            return Err(LinkPreviewError::SsrfBlocked(format!(
                "Host '{}' resolved to blocked IP '{}'",
                parsed.host,
                addr.ip()
            )));
        }
        if chosen.is_none() {
            chosen = Some(addr);
        }
    }

    chosen.ok_or_else(|| LinkPreviewError::FetchFailed("DNS returned no addresses".into()))
}

/// Fetches OpenGraph metadata for a sender-provided URL with strict SSRF protection,
/// 3-second timeout, 128 KiB read cap, and zero SVG thumbnails.
pub async fn generate_link_preview(raw_url: &str) -> Result<Option<LinkPreview>, LinkPreviewError> {
    let parsed = validate_preview_url(raw_url)?;
    let addr = resolve_public_addr(&parsed).await?;

    let html = match parsed.scheme {
        UrlScheme::Http => fetch_http_html(addr, &parsed).await?,
        UrlScheme::Https => fetch_https_html(addr, &parsed).await?,
    };

    Ok(parse_opengraph_html(&parsed.normalized_url, &html))
}

async fn fetch_http_html(
    addr: SocketAddr,
    parsed: &ParsedPreviewUrl,
) -> Result<String, LinkPreviewError> {
    tokio::time::timeout(PREVIEW_FETCH_TIMEOUT, async {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|e| LinkPreviewError::FetchFailed(format!("TCP connect failed: {e}")))?;

        let host_header = if parsed.port == 80 {
            parsed.host.clone()
        } else {
            format!("{}:{}", parsed.host, parsed.port)
        };
        let req = format!(
            "GET {} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             User-Agent: TruongChat-LinkPreview/1.0\r\n\
             Accept: text/html, application/xhtml+xml;q=0.9\r\n\
             Accept-Encoding: identity\r\n\
             Connection: close\r\n\r\n",
            parsed.path_and_query
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| LinkPreviewError::FetchFailed(format!("HTTP write failed: {e}")))?;

        let mut raw = Vec::with_capacity(8192);
        let mut limited = stream.take((MAX_PREVIEW_FETCH_BYTES + 8192) as u64);
        limited
            .read_to_end(&mut raw)
            .await
            .map_err(|e| LinkPreviewError::FetchFailed(format!("HTTP read failed: {e}")))?;

        extract_http_html_body(&raw)
    })
    .await
    .map_err(|_| LinkPreviewError::FetchFailed("HTTP fetch timed out".into()))?
}

async fn fetch_https_html(
    addr: SocketAddr,
    parsed: &ParsedPreviewUrl,
) -> Result<String, LinkPreviewError> {
    // Pin DNS resolution to our already-validated public IP so no second lookup or DNS rebinding
    // can redirect the TLS connection to a private/loopback address, and forbid redirects.
    let resolve_arg = format!("{}:{}:{}", parsed.host, parsed.port, addr.ip());
    let mut cmd = tokio::process::Command::new("curl");
    cmd.args([
        "--silent",
        "--show-error",
        "--fail",
        "--proto",
        "=https",
        "--max-redirs",
        "0",
        "--max-time",
        "3",
        "--max-filesize",
        &MAX_PREVIEW_FETCH_BYTES.to_string(),
        "--resolve",
        &resolve_arg,
        "--header",
        "Accept: text/html, application/xhtml+xml;q=0.9",
        "--user-agent",
        "TruongChat-LinkPreview/1.0",
        "--",
        &parsed.normalized_url,
    ]);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());

    let output = tokio::time::timeout(PREVIEW_FETCH_TIMEOUT, cmd.output())
        .await
        .map_err(|_| LinkPreviewError::FetchFailed("HTTPS fetch timed out".into()))?
        .map_err(|e| LinkPreviewError::FetchFailed(format!("HTTPS fetch unavailable: {e}")))?;

    if !output.status.success() {
        return Err(LinkPreviewError::FetchFailed(format!(
            "HTTPS fetch exited with status {}",
            output.status
        )));
    }
    let slice = &output.stdout[..output.stdout.len().min(MAX_PREVIEW_FETCH_BYTES)];
    Ok(String::from_utf8_lossy(slice).into_owned())
}

fn extract_http_html_body(raw: &[u8]) -> Result<String, LinkPreviewError> {
    let Some(split_pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(LinkPreviewError::FetchFailed(
            "Malformed HTTP response".into(),
        ));
    };
    let head = String::from_utf8_lossy(&raw[..split_pos]);
    let status_line = head.lines().next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status_code) {
        return Err(LinkPreviewError::FetchFailed(format!(
            "HTTP status {status_code}"
        )));
    }

    let mut is_chunked = false;
    let mut is_html = true;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            let val = value.trim().to_ascii_lowercase();
            if name.eq_ignore_ascii_case("transfer-encoding") && val.contains("chunked") {
                is_chunked = true;
            } else if name.eq_ignore_ascii_case("content-type") {
                is_html = val.contains("text/html") || val.contains("application/xhtml");
            }
        }
    }
    if !is_html {
        return Ok(String::new());
    }

    let body_raw = &raw[split_pos + 4..];
    let capped = &body_raw[..body_raw.len().min(MAX_PREVIEW_FETCH_BYTES)];
    let body_bytes = if is_chunked {
        decode_chunked_capped(capped, MAX_PREVIEW_FETCH_BYTES)
    } else {
        capped.to_vec()
    };
    Ok(String::from_utf8_lossy(&body_bytes).into_owned())
}

fn decode_chunked_capped(input: &[u8], cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < input.len() && out.len() < cap {
        let Some(crlf) = input[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&input[pos..pos + crlf]).unwrap_or("");
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        pos += crlf + 2;
        if chunk_len == 0 || pos >= input.len() {
            break;
        }
        let avail = (input.len() - pos).min(chunk_len).min(cap - out.len());
        out.extend_from_slice(&input[pos..pos + avail]);
        pos = pos.saturating_add(chunk_len).saturating_add(2);
    }
    out
}

/// Parses OpenGraph `<meta property="og:title|og:description|og:site_name">` and `<title>` tags
/// from an HTML document.
///
/// Guarantees:
/// - `thumb_data_url` is always `None` (zero SVG thumbnails, zero secondary fetches).
/// - Caps HTML scanned to `MAX_PREVIEW_FETCH_BYTES`.
#[must_use]
pub fn parse_opengraph_html(url: &str, html: &str) -> Option<LinkPreview> {
    let scan_end = floor_char_boundary(html, MAX_PREVIEW_FETCH_BYTES);
    let doc = &html[..scan_end];

    let mut og_title: Option<String> = None;
    let mut og_description: Option<String> = None;
    let mut og_site_name: Option<String> = None;
    let mut meta_description: Option<String> = None;

    let lower = doc.to_ascii_lowercase();
    let mut cursor = 0usize;
    while let Some(rel_start) = lower[cursor..].find("<meta") {
        let tag_start = cursor + rel_start;
        let after_meta = tag_start + 5;
        // Ensure `<meta` is followed by whitespace or `/` (not `<metatag`).
        let next_byte = lower.as_bytes().get(after_meta).copied();
        if !matches!(next_byte, Some(b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            cursor = after_meta;
            continue;
        }
        let Some(rel_end) = doc[after_meta..].find('>') else {
            break;
        };
        let tag_body = &doc[after_meta..after_meta + rel_end];
        cursor = after_meta + rel_end + 1;

        let attrs = parse_html_attributes(tag_body);
        let key = attrs
            .iter()
            .find(|(k, _)| k == "property" || k == "name")
            .map(|(_, v)| v.trim().to_ascii_lowercase());
        let content = attrs
            .iter()
            .find(|(k, _)| k == "content")
            .map(|(_, v)| sanitize_text(v));

        let (Some(key), Some(val)) = (key, content) else {
            continue;
        };
        if val.is_empty() {
            continue;
        }

        match key.as_str() {
            "og:title" if og_title.is_none() => {
                og_title = Some(truncate_chars(&val, MAX_TITLE_CHARS))
            }
            "og:description" if og_description.is_none() => {
                og_description = Some(truncate_chars(&val, MAX_DESC_CHARS));
            }
            "og:site_name" if og_site_name.is_none() => {
                og_site_name = Some(truncate_chars(&val, MAX_SITE_CHARS));
            }
            "description" if meta_description.is_none() => {
                meta_description = Some(truncate_chars(&val, MAX_DESC_CHARS));
            }
            _ => {}
        }
    }

    let title = og_title
        .or_else(|| extract_html_title(doc, &lower).map(|t| truncate_chars(&t, MAX_TITLE_CHARS)));
    let description = og_description.or(meta_description);

    if title.is_none() && description.is_none() {
        return None;
    }

    let site_name = og_site_name.or_else(|| {
        validate_preview_url(url)
            .ok()
            .map(|p| truncate_chars(&p.host, MAX_SITE_CHARS))
    });

    Some(LinkPreview {
        url: url.to_owned(),
        title,
        description,
        site_name,
        thumb_data_url: None,
    })
}

fn extract_html_title(doc: &str, lower: &str) -> Option<String> {
    let start_tag = lower.find("<title")?;
    let open_end = lower[start_tag..].find('>')? + start_tag + 1;
    let close_start = lower[open_end..].find("</title>")? + open_end;
    let cleaned = sanitize_text(&doc[open_end..close_start]);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn parse_html_attributes(tag_body: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = tag_body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = tag_body[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let slice = &tag_body[val_start..i];
            if i < bytes.len() {
                i += 1;
            }
            slice.to_owned()
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            tag_body[val_start..i].to_owned()
        };
        if !name.is_empty() {
            attrs.push((name, val));
        }
    }
    attrs
}

fn sanitize_text(raw: &str) -> String {
    let decoded = decode_html_entities(raw);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_html_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if s.len() <= max_bytes {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_schemes_and_rejects_non_http() {
        assert!(validate_preview_url("https://example.com/article").is_ok());
        assert!(validate_preview_url("http://example.com:8080/page?a=1#top").is_ok());

        for bad in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "ftp://example.com/file",
            "gopher://example.com/",
            "https://user:pass@example.com/",
            "https://example.com/a b",
            "https://example.com/\r\nX-Injected: 1",
        ] {
            assert!(
                matches!(
                    validate_preview_url(bad),
                    Err(LinkPreviewError::InvalidUrl(_))
                ),
                "expected InvalidUrl for {bad:?}"
            );
        }
    }

    #[test]
    fn strictly_blocks_all_ssrf_private_loopback_and_local_targets() {
        let blocked_urls = [
            "http://127.0.0.1/",
            "http://127.0.0.2:8080/secret",
            "http://127.255.255.254/",
            "http://10.0.0.1/admin",
            "http://10.255.0.5/",
            "http://172.16.0.1/",
            "http://172.31.255.254/",
            "http://192.168.0.1/",
            "http://192.168.1.100:9000/",
            "http://169.254.169.254/latest/meta-data/",
            "http://0.0.0.0/",
            "http://0.1.2.3/",
            "http://[::1]/",
            "http://[::]/",
            "http://[fc00::1]/",
            "http://[fd12:3456:789a::1]/",
            "http://[fe80::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:10.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://localhost/metrics",
            "https://sub.localhost/",
            "http://printer.local/",
            "http://router.LOCAL/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://100.64.0.1/",
        ];

        for url in blocked_urls {
            let res = validate_preview_url(url);
            assert!(
                matches!(res, Err(LinkPreviewError::SsrfBlocked(_))),
                "expected SsrfBlocked for {url}, got {res:?}"
            );
        }

        // Public IPs outside private/reserved ranges must pass pre-check
        assert!(validate_preview_url("https://1.1.1.1/").is_ok());
        assert!(validate_preview_url("https://8.8.8.8/").is_ok());
        assert!(validate_preview_url("https://172.15.0.1/").is_ok());
        assert!(validate_preview_url("https://172.32.0.1/").is_ok());
        assert!(validate_preview_url("https://[2606:4700:4700::1111]/").is_ok());
    }

    #[test]
    fn parses_opengraph_meta_tags_entities_and_never_emits_svg_thumbnails() {
        let html = r#"
        <!doctype html>
        <html>
          <head>
            <title>Fallback Title</title>
            <meta property="og:title" content="TruongChat &amp; 4K60 Mesh" />
            <meta content='Serverless P2P voice &amp; zero-copy video' property='og:description'>
            <meta property="og:site_name" content="TruongChat">
            <meta property="og:image" content="data:image/svg+xml,<svg onload=alert(1)/>">
          </head>
          <body>Hello</body>
        </html>
        "#;

        let preview = parse_opengraph_html("https://example.com/post", html)
            .expect("should parse OpenGraph metadata");
        assert_eq!(preview.url, "https://example.com/post");
        assert_eq!(preview.title.as_deref(), Some("TruongChat & 4K60 Mesh"));
        assert_eq!(
            preview.description.as_deref(),
            Some("Serverless P2P voice & zero-copy video")
        );
        assert_eq!(preview.site_name.as_deref(), Some("TruongChat"));
        assert_eq!(preview.thumb_data_url, None);
    }

    #[test]
    fn falls_back_to_html_title_and_meta_description() {
        let html = r#"
        <html><head>
          <title>  Simple   Page &lt;v1&gt;  </title>
          <meta name="description" content="Clean fallback description&#39;s text">
        </head></html>
        "#;

        let preview =
            parse_opengraph_html("https://example.org/docs", html).expect("fallback preview");
        assert_eq!(preview.title.as_deref(), Some("Simple Page <v1>"));
        assert_eq!(
            preview.description.as_deref(),
            Some("Clean fallback description's text")
        );
        assert_eq!(preview.site_name.as_deref(), Some("example.org"));
        assert_eq!(preview.thumb_data_url, None);
    }

    #[tokio::test]
    async fn generate_link_preview_blocks_loopback_http_server() {
        let res = generate_link_preview("http://127.0.0.1:80/secret").await;
        assert!(matches!(res, Err(LinkPreviewError::SsrfBlocked(_))));
    }
}
