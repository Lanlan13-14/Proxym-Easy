//! Blocking HTTP(S) download for rule-set containers.
//!
//! A body is published only after its container magic is identified and
//! `RuleSet::parse` accepts it. Network, framing, and validation failures keep
//! the previous published body and return those bytes instead of deleting them.
//! Redirects stay on HTTP(S), never carry credentials, and are capped.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use url::Url;

use crate::rule_set::{RuleSet, RuleSetFormat};
use crate::rule_sources::cache::{read_published, unix_now, RuleSourceCache};
use crate::rule_sources::error::{RuleFormatKind, RuleSourceError, RuleSourceResult};
use crate::rule_sources::source::{validate_http_url, RuleSourceConfig};

const MAX_REDIRECTS: usize = 3;
const MAX_CONNECT_ATTEMPTS: usize = 3;
const TIMEOUT: Duration = Duration::from_secs(20);
/// Header block, including the status line and excluding the final CRLF pair.
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADER_COUNT: usize = 64;
const MAX_CHUNK_LINE: usize = 256;
const MAX_CHUNKS: usize = 100_000;
const MAX_TRAILER_BYTES: usize = 8 * 1024;
const MAX_TARGET_BYTES: usize = 8 * 1024;
/// Extra raw bytes allowed for chunk sizes, extensions, and trailers.
const MAX_FRAMING_BYTES: u64 = 1024 * 1024;
/// Hard ceiling so a huge `size_limit_bytes` cannot force an unbounded allocation.
const ABSOLUTE_BODY_CAP: u64 = 64 * 1024 * 1024;
const SRS_MAGIC: &[u8] = b"SRS";
const MRS_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];

pub fn load_configured(
    sources: &[RuleSourceConfig],
) -> RuleSourceResult<std::collections::HashMap<String, RuleSet>> {
    let mut loaded = std::collections::HashMap::new();
    for source in sources {
        let bytes = load_source(source)?;
        let format = identify_format(source, &bytes)?;
        let parsed = RuleSet::parse(rule_format(format), &bytes).map_err(|detail| {
            RuleSourceError::Malformed {
                format: format.name(),
                detail: format!("{}: {detail}", source.name),
            }
        })?;
        loaded.insert(source.name.clone(), parsed);
    }
    Ok(loaded)
}

pub fn load_source(config: &RuleSourceConfig) -> RuleSourceResult<Vec<u8>> {
    config.validate()?;
    let mut cache = RuleSourceCache::open(config)?;
    if !cache.update_due(config, unix_now())? {
        if let Some(body) = read_published(&cache)? {
            return Ok(body);
        }
    }
    let previous = read_published(&cache)?;
    let downloaded = match download(config) {
        Ok(body) => body,
        Err(error) => return keep_previous(&config.name, previous, error),
    };
    let format = match validated_container(config, &downloaded) {
        Ok(format) => format,
        Err(error) => return keep_previous(&config.name, previous, error),
    };
    match cache.replace(config, format, &downloaded, unix_now()) {
        Ok(_) => Ok(downloaded),
        Err(error) => keep_previous(&config.name, previous, error),
    }
}

fn keep_previous(
    name: &str,
    previous: Option<Vec<u8>>,
    error: RuleSourceError,
) -> RuleSourceResult<Vec<u8>> {
    match previous {
        Some(body) => {
            tracing::warn!(
                %error,
                rule_source = name,
                "rule source update failed; keeping last known good"
            );
            Ok(body)
        }
        None => Err(error),
    }
}

/// Identify the container, then require a full successful decode before the
/// caller is allowed to publish `body`.
fn validated_container(config: &RuleSourceConfig, body: &[u8]) -> RuleSourceResult<RuleFormatKind> {
    let limit = body_limit(config);
    if body.len() as u64 > limit {
        return Err(RuleSourceError::Cache(format!(
            "{} is {} bytes, limit is {limit}",
            config.name,
            body.len()
        )));
    }
    let format = identify_format(config, body)?;
    RuleSet::parse(rule_format(format), body).map_err(|detail| RuleSourceError::Malformed {
        format: format.name(),
        detail: format!("{}: {detail}", config.name),
    })?;
    Ok(format)
}

pub(crate) fn identify_format(
    config: &RuleSourceConfig,
    body: &[u8],
) -> RuleSourceResult<RuleFormatKind> {
    let found = if body.starts_with(SRS_MAGIC) {
        RuleFormatKind::Srs
    } else if body.starts_with(MRS_MAGIC) {
        RuleFormatKind::Mrs
    } else {
        return Err(RuleSourceError::WrongMagic {
            expected: "srs or mrs",
            found: body.iter().copied().take(8).collect(),
        });
    };
    if let Some(expected) = config.format {
        if expected.kind() != found {
            return Err(RuleSourceError::MismatchedFormat {
                expected: expected.kind(),
                found,
            });
        }
    }
    Ok(found)
}

fn rule_format(format: RuleFormatKind) -> RuleSetFormat {
    match format {
        RuleFormatKind::Srs => RuleSetFormat::Srs,
        RuleFormatKind::Mrs => RuleSetFormat::Mrs,
    }
}

fn body_limit(config: &RuleSourceConfig) -> u64 {
    config.size_limit_bytes.min(ABSOLUTE_BODY_CAP)
}

fn download(config: &RuleSourceConfig) -> RuleSourceResult<Vec<u8>> {
    let limit = body_limit(config);
    let mut url = config.url.clone();
    for hop in 0..=MAX_REDIRECTS {
        let response = request(&url, limit)?;
        if is_redirect(response.status) {
            if hop == MAX_REDIRECTS {
                return Err(RuleSourceError::InvalidUrl(
                    "rule source exceeded the redirect limit".into(),
                ));
            }
            let location = response
                .location
                .ok_or_else(|| RuleSourceError::InvalidUrl("redirect has no location".into()))?;
            url = resolve_redirect(&url, &location)?;
            continue;
        }
        if response.status != 200 {
            return Err(RuleSourceError::Cache(format!(
                "rule source returned HTTP {}",
                response.status
            )));
        }
        return Ok(response.body);
    }
    Err(RuleSourceError::InvalidUrl(
        "rule source exceeded the redirect limit".into(),
    ))
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Resolve `location` against `current` with the WHATWG/URL join rules, then
/// re-apply the http(s), no-credential, no-fragment policy. Backslash and
/// control characters are rejected before join so they cannot change the host.
fn resolve_redirect(current: &str, location: &str) -> RuleSourceResult<String> {
    if location.is_empty() || location.len() > MAX_TARGET_BYTES {
        return Err(RuleSourceError::InvalidUrl(
            "redirect location is empty or too long".into(),
        ));
    }
    if location
        .bytes()
        .any(|byte| byte < 0x20 || byte == 0x7f || byte == b'\\' || byte == b' ')
    {
        return Err(RuleSourceError::InvalidUrl(
            "redirect location contains forbidden characters".into(),
        ));
    }
    let base =
        Url::parse(current).map_err(|error| RuleSourceError::InvalidUrl(error.to_string()))?;
    let mut next = base
        .join(location)
        .map_err(|error| RuleSourceError::InvalidUrl(error.to_string()))?;
    next.set_fragment(None);
    if !next.username().is_empty() || next.password().is_some() {
        return Err(RuleSourceError::InvalidUrl(
            "redirect contains credentials".into(),
        ));
    }
    if next.scheme() != "http" && next.scheme() != "https" {
        return Err(RuleSourceError::InvalidUrl(
            "redirect is not http(s)".into(),
        ));
    }
    if next.host_str().is_none() {
        return Err(RuleSourceError::InvalidUrl("redirect has no host".into()));
    }
    let serial = next.as_str().to_owned();
    validate_http_url(&serial)?;
    Ok(serial)
}

struct HttpResponse {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
}

fn request(url: &str, body_limit: u64) -> RuleSourceResult<HttpResponse> {
    validate_http_url(url)?;
    let parsed = Url::parse(url).map_err(|error| RuleSourceError::InvalidUrl(error.to_string()))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RuleSourceError::InvalidUrl(format!(
            "{url:?} contains credentials"
        )));
    }
    let https = match parsed.scheme() {
        "https" => true,
        "http" => false,
        _ => {
            return Err(RuleSourceError::InvalidUrl(format!(
                "{url:?} is not http(s)"
            )))
        }
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| RuleSourceError::InvalidUrl(format!("{url:?} has no host")))?
        .to_owned();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| RuleSourceError::InvalidUrl(format!("{url:?} has no port")))?;
    let target = origin_form(&parsed)?;
    let host_header = host_header_value(&host, port, https)?;
    let payload = build_request(&target, &host_header)?;
    let mut tcp = connect_host(&host, port)?;
    if https {
        https_roundtrip(&mut tcp, &host, &payload, body_limit)
    } else {
        http_roundtrip(&mut tcp, &payload, body_limit)
    }
}

fn origin_form(url: &Url) -> RuleSourceResult<String> {
    let serial = url.as_str();
    let after = serial
        .split_once("://")
        .map(|(_, rest)| rest)
        .ok_or_else(|| RuleSourceError::InvalidUrl("missing scheme".into()))?;
    let path = if let Some(rest) = after.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| RuleSourceError::InvalidUrl("unclosed IPv6 host".into()))?;
        let mut tail = &rest[end + 1..];
        if let Some(stripped) = tail.strip_prefix(':') {
            let port_len = stripped.bytes().take_while(u8::is_ascii_digit).count();
            tail = &stripped[port_len..];
        }
        tail
    } else {
        let end = after.find(['/', '?']).unwrap_or(after.len());
        &after[end..]
    };
    let target = if path.is_empty() {
        "/".to_owned()
    } else if let Some(query) = path.strip_prefix('?') {
        format!("/?{query}")
    } else {
        path.to_owned()
    };
    if !target.starts_with('/')
        || target.len() > MAX_TARGET_BYTES
        || target
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return Err(RuleSourceError::InvalidUrl(
            "request target is empty, too long, or contains forbidden characters".into(),
        ));
    }
    Ok(target)
}

fn host_header_value(host: &str, port: u16, https: bool) -> RuleSourceResult<String> {
    if host.is_empty()
        || host.len() > 253
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'_'))
    {
        return Err(RuleSourceError::InvalidUrl(
            "rule source host is not a usable HTTP host".into(),
        ));
    }
    let default_port = if https { 443 } else { 80 };
    let value = if host.contains(':') {
        if port == default_port {
            format!("[{host}]")
        } else {
            format!("[{host}]:{port}")
        }
    } else if port == default_port {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    };
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return Err(RuleSourceError::InvalidUrl(
            "rule source host header contains forbidden characters".into(),
        ));
    }
    Ok(value)
}

fn build_request(target: &str, host: &str) -> RuleSourceResult<Vec<u8>> {
    if host.len() > 512 {
        return Err(RuleSourceError::InvalidUrl(
            "rule source host header is too long".into(),
        ));
    }
    Ok(format!(
        "GET {target} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: nuvex\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
    )
    .into_bytes())
}

fn connect_host(host: &str, port: u16) -> RuleSourceResult<TcpStream> {
    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|error| RuleSourceError::Cache(format!("cannot resolve {host}: {error}")))?;
    let mut last_error = None;
    for (tried, address) in addresses.enumerate() {
        if tried == MAX_CONNECT_ATTEMPTS {
            break;
        }
        match TcpStream::connect_timeout(&address, TIMEOUT) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(TIMEOUT))
                    .map_err(|error| RuleSourceError::Cache(error.to_string()))?;
                stream
                    .set_write_timeout(Some(TIMEOUT))
                    .map_err(|error| RuleSourceError::Cache(error.to_string()))?;
                return Ok(stream);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(RuleSourceError::Cache(match last_error {
        Some(error) => format!("cannot connect to {host}: {error}"),
        None => format!("{host} did not resolve"),
    }))
}

fn https_roundtrip(
    tcp: &mut TcpStream,
    host: &str,
    request: &[u8],
    body_limit: u64,
) -> RuleSourceResult<HttpResponse> {
    use quinn::rustls::pki_types::ServerName;
    use quinn::rustls::{ClientConfig, ClientConnection, RootCertStore, Stream};
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Same ring provider as the QUIC stack. See hysteria2::ring_provider.
    #[allow(deprecated)]
    let provider = Arc::new(quinn::rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&quinn::rustls::version::TLS13])
        .map_err(|error| RuleSourceError::Cache(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_owned())
        .map_err(|_| RuleSourceError::InvalidUrl(format!("invalid TLS name {host}")))?;
    let mut connection = ClientConnection::new(Arc::new(config), name)
        .map_err(|error| RuleSourceError::Cache(error.to_string()))?;
    let mut tls = Stream::new(&mut connection, tcp);
    http_roundtrip(&mut tls, request, body_limit)
}

fn http_roundtrip<S: Read + Write>(
    stream: &mut S,
    request: &[u8],
    body_limit: u64,
) -> RuleSourceResult<HttpResponse> {
    write_all_timeout(stream, request)?;
    let mut reader = LimitedReader {
        inner: stream,
        read: 0,
        limit: (MAX_HEADER_BYTES as u64)
            .saturating_add(body_limit)
            .saturating_add(MAX_FRAMING_BYTES),
        deadline: Instant::now() + TIMEOUT,
        pending: Vec::new(),
        pending_pos: 0,
    };
    let (head, rest) = read_head(&mut reader)?;
    reader.pending = rest;
    reader.pending_pos = 0;
    if is_redirect(head.status) {
        // Headers are already bounded. Do not pull a redirect body into memory.
        reader.limit = reader.read;
        return Ok(HttpResponse {
            status: head.status,
            location: head.location,
            body: Vec::new(),
        });
    }
    if head.status != 200 {
        return Ok(HttpResponse {
            status: head.status,
            location: None,
            body: Vec::new(),
        });
    }
    let body = read_bounded_body(&mut reader, &head, body_limit)?;
    Ok(HttpResponse {
        status: head.status,
        location: None,
        body,
    })
}

fn write_all_timeout<S: Write>(stream: &mut S, bytes: &[u8]) -> RuleSourceResult<()> {
    let mut offset = 0usize;
    while offset < bytes.len() {
        match stream.write(&bytes[offset..]) {
            Ok(0) => {
                return Err(RuleSourceError::Cache(
                    "rule source connection closed while writing".into(),
                ))
            }
            Ok(count) => offset += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if is_timeout(&error) => {
                return Err(RuleSourceError::Cache("rule source timed out".into()))
            }
            Err(error) => {
                return Err(RuleSourceError::Cache(format!(
                    "rule source write failed: {error}"
                )))
            }
        }
    }
    stream
        .flush()
        .map_err(|error| RuleSourceError::Cache(format!("rule source write failed: {error}")))
}

struct ResponseHead {
    status: u16,
    location: Option<String>,
    content_length: Option<u64>,
    chunked: bool,
}

struct LimitedReader<'a, R> {
    inner: &'a mut R,
    read: u64,
    limit: u64,
    deadline: Instant,
    pending: Vec<u8>,
    pending_pos: usize,
}

impl<'a, R: Read> LimitedReader<'a, R> {
    fn read(&mut self, buf: &mut [u8]) -> RuleSourceResult<usize> {
        if Instant::now() >= self.deadline {
            return Err(RuleSourceError::Cache("rule source timed out".into()));
        }
        if self.pending_pos < self.pending.len() {
            let count = (self.pending.len() - self.pending_pos).min(buf.len());
            buf[..count].copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + count]);
            self.pending_pos += count;
            if self.pending_pos >= self.pending.len() {
                self.pending.clear();
                self.pending_pos = 0;
            }
            return Ok(count);
        }
        if self.read >= self.limit {
            return Err(RuleSourceError::Cache(
                "HTTP response exceeds the total size limit".into(),
            ));
        }
        let room = usize::try_from(self.limit - self.read).unwrap_or(usize::MAX);
        let max = buf.len().min(room);
        if max == 0 {
            return Err(RuleSourceError::Cache(
                "HTTP response exceeds the total size limit".into(),
            ));
        }
        loop {
            match self.inner.read(&mut buf[..max]) {
                Ok(count) => {
                    self.read += count as u64;
                    return Ok(count);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if is_timeout(&error) => {
                    return Err(RuleSourceError::Cache("rule source timed out".into()))
                }
                Err(error) => {
                    return Err(RuleSourceError::Cache(format!(
                        "rule source read failed: {error}"
                    )))
                }
            }
        }
    }
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

fn read_head<R: Read>(
    reader: &mut LimitedReader<'_, R>,
) -> RuleSourceResult<(ResponseHead, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut scratch = [0u8; 1024];
    loop {
        if let Some(end) = find_separator(&buf) {
            let rest = buf.split_off(end + 4);
            buf.truncate(end);
            if buf.len() > MAX_HEADER_BYTES {
                return Err(RuleSourceError::Cache(format!(
                    "HTTP headers exceed {MAX_HEADER_BYTES} bytes"
                )));
            }
            if buf.contains(&0) {
                return Err(RuleSourceError::Cache(
                    "HTTP header contains a NUL byte".into(),
                ));
            }
            let text = std::str::from_utf8(&buf)
                .map_err(|_| RuleSourceError::Cache("HTTP header is not UTF-8".into()))?;
            return Ok((parse_header_block(text)?, rest));
        }
        // The separator may finish three bytes past the header-block cap.
        if buf.len() >= MAX_HEADER_BYTES + 3 {
            return Err(RuleSourceError::Cache(format!(
                "HTTP headers exceed {MAX_HEADER_BYTES} bytes"
            )));
        }
        let want = (MAX_HEADER_BYTES + 3 - buf.len()).min(scratch.len());
        let count = reader.read(&mut scratch[..want])?;
        if count == 0 {
            return Err(RuleSourceError::Cache("truncated HTTP headers".into()));
        }
        buf.extend_from_slice(&scratch[..count]);
    }
}

fn find_separator(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_header_block(block: &str) -> RuleSourceResult<ResponseHead> {
    let mut lines = block.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| RuleSourceError::Cache("missing HTTP status line".into()))?;
    let status = parse_status(status_line)?;
    let mut location = None;
    let mut content_length = None;
    let mut chunked = false;
    let mut saw_transfer_encoding = false;
    let mut saw_content_encoding = false;
    let mut count = 0usize;
    for line in lines {
        if line.is_empty() {
            return Err(RuleSourceError::Cache(
                "HTTP header block contains an empty line".into(),
            ));
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(RuleSourceError::Cache(
                "HTTP obs-fold is not accepted".into(),
            ));
        }
        count += 1;
        if count > MAX_HEADER_COUNT {
            return Err(RuleSourceError::Cache(format!(
                "HTTP response has more than {MAX_HEADER_COUNT} headers"
            )));
        }
        let Some((name, raw_value)) = line.split_once(':') else {
            return Err(RuleSourceError::Cache(
                "HTTP header line has no colon".into(),
            ));
        };
        if name.is_empty() || !name.bytes().all(is_tchar) {
            return Err(RuleSourceError::Cache(
                "HTTP header name is not a token".into(),
            ));
        }
        let value = raw_value.trim_matches(|character| character == ' ' || character == '\t');
        if value.bytes().any(|byte| !(0x20..0x7f).contains(&byte)) {
            return Err(RuleSourceError::Cache(
                "HTTP header value is not visible ASCII".into(),
            ));
        }
        if name.eq_ignore_ascii_case("location") {
            if location.is_some() {
                return Err(RuleSourceError::Cache(
                    "HTTP response repeats location".into(),
                ));
            }
            location = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(RuleSourceError::Cache(
                    "HTTP response repeats content-length".into(),
                ));
            }
            content_length = Some(parse_content_length(value)?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if saw_transfer_encoding {
                return Err(RuleSourceError::Cache(
                    "HTTP response repeats transfer-encoding".into(),
                ));
            }
            saw_transfer_encoding = true;
            if !value.eq_ignore_ascii_case("chunked") {
                return Err(RuleSourceError::Cache(
                    "HTTP transfer-encoding must be exactly chunked".into(),
                ));
            }
            chunked = true;
        } else if name.eq_ignore_ascii_case("content-encoding") {
            if saw_content_encoding {
                return Err(RuleSourceError::Cache(
                    "HTTP response repeats content-encoding".into(),
                ));
            }
            saw_content_encoding = true;
            if !value.eq_ignore_ascii_case("identity") {
                return Err(RuleSourceError::Cache(
                    "HTTP content-encoding must be identity".into(),
                ));
            }
        }
    }
    if chunked && content_length.is_some() {
        return Err(RuleSourceError::Cache(
            "HTTP response combines content-length with chunked encoding".into(),
        ));
    }
    Ok(ResponseHead {
        status,
        location,
        content_length,
        chunked,
    })
}

fn parse_status(line: &str) -> RuleSourceResult<u16> {
    let mut parts = line.split(' ');
    let version = parts
        .next()
        .ok_or_else(|| RuleSourceError::Cache("invalid HTTP status line".into()))?;
    let code = parts
        .next()
        .ok_or_else(|| RuleSourceError::Cache("invalid HTTP status line".into()))?;
    if version != "HTTP/1.0" && version != "HTTP/1.1" {
        return Err(RuleSourceError::Cache(
            "HTTP version is not 1.0 or 1.1".into(),
        ));
    }
    if code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(RuleSourceError::Cache("invalid HTTP status code".into()));
    }
    code.parse::<u16>()
        .map_err(|_| RuleSourceError::Cache("invalid HTTP status code".into()))
}

fn parse_content_length(value: &str) -> RuleSourceResult<u64> {
    if value.is_empty() || value.len() > 20 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(RuleSourceError::Cache("invalid HTTP content length".into()));
    }
    value
        .parse::<u64>()
        .map_err(|_| RuleSourceError::Cache("invalid HTTP content length".into()))
}

fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn read_bounded_body<R: Read>(
    reader: &mut LimitedReader<'_, R>,
    head: &ResponseHead,
    limit: u64,
) -> RuleSourceResult<Vec<u8>> {
    if head.chunked {
        return read_chunked(reader, limit);
    }
    let Some(length) = head.content_length else {
        return Err(RuleSourceError::Cache(
            "HTTP response body is neither chunked nor content-length bounded".into(),
        ));
    };
    if length > limit {
        return Err(RuleSourceError::Cache(format!(
            "HTTP content length {length} exceeds {limit} bytes"
        )));
    }
    let length = usize::try_from(length)
        .map_err(|_| RuleSourceError::Cache("HTTP content length does not fit".into()))?;
    let mut body = Vec::new();
    read_exact(reader, &mut body, length)?;
    Ok(body)
}

/// Decode chunked transfer coding. Any framing error drops the partial body.
fn read_chunked<R: Read>(
    reader: &mut LimitedReader<'_, R>,
    limit: u64,
) -> RuleSourceResult<Vec<u8>> {
    let mut body = Vec::new();
    for _ in 0..MAX_CHUNKS {
        let line = read_crlf_line(reader, MAX_CHUNK_LINE)?;
        let line = std::str::from_utf8(&line)
            .map_err(|_| RuleSourceError::Cache("HTTP chunk size is not UTF-8".into()))?;
        let size_token = line
            .split(';')
            .next()
            .unwrap_or("")
            .trim_matches(|character| character == ' ' || character == '\t');
        if size_token.is_empty()
            || size_token.len() > 16
            || !size_token.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(RuleSourceError::Cache("invalid HTTP chunk size".into()));
        }
        let size = u64::from_str_radix(size_token, 16)
            .map_err(|_| RuleSourceError::Cache("invalid HTTP chunk size".into()))?;
        if size == 0 {
            read_trailers(reader)?;
            return Ok(body);
        }
        let next = (body.len() as u64)
            .checked_add(size)
            .ok_or_else(|| RuleSourceError::Cache("HTTP chunk exceeds the body limit".into()))?;
        if next > limit {
            return Err(RuleSourceError::Cache(format!(
                "HTTP chunked body exceeds {limit} bytes"
            )));
        }
        let size = usize::try_from(size)
            .map_err(|_| RuleSourceError::Cache("HTTP chunk size does not fit".into()))?;
        read_exact(reader, &mut body, size)?;
        let mut crlf = Vec::new();
        read_exact(reader, &mut crlf, 2)?;
        if crlf.as_slice() != b"\r\n" {
            return Err(RuleSourceError::Cache(
                "HTTP chunk is not followed by CRLF".into(),
            ));
        }
    }
    Err(RuleSourceError::Cache(
        "HTTP chunked body has too many chunks".into(),
    ))
}

fn read_trailers<R: Read>(reader: &mut LimitedReader<'_, R>) -> RuleSourceResult<()> {
    let mut total = 0usize;
    loop {
        let line = read_crlf_line(reader, MAX_CHUNK_LINE)?;
        if line.is_empty() {
            return Ok(());
        }
        if line
            .first()
            .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            return Err(RuleSourceError::Cache(
                "HTTP trailer obs-fold is not accepted".into(),
            ));
        }
        total = total.saturating_add(line.len().saturating_add(2));
        if total > MAX_TRAILER_BYTES {
            return Err(RuleSourceError::Cache(
                "HTTP trailers exceed the size limit".into(),
            ));
        }
    }
}

fn read_crlf_line<R: Read>(
    reader: &mut LimitedReader<'_, R>,
    max: usize,
) -> RuleSourceResult<Vec<u8>> {
    let mut line = Vec::new();
    let mut saw_cr = false;
    loop {
        let mut byte = [0u8; 1];
        let count = reader.read(&mut byte)?;
        if count == 0 {
            return Err(RuleSourceError::Cache("truncated HTTP line".into()));
        }
        if saw_cr && byte[0] == b'\n' {
            return Ok(line);
        }
        if byte[0] == b'\n' || saw_cr {
            return Err(RuleSourceError::Cache(
                "HTTP line is not terminated by CRLF".into(),
            ));
        }
        if byte[0] == b'\r' {
            saw_cr = true;
            continue;
        }
        if line.len() >= max {
            return Err(RuleSourceError::Cache("HTTP line exceeds its limit".into()));
        }
        line.push(byte[0]);
    }
}

fn read_exact<R: Read>(
    reader: &mut LimitedReader<'_, R>,
    output: &mut Vec<u8>,
    count: usize,
) -> RuleSourceResult<()> {
    let start = output.len();
    output
        .try_reserve(count)
        .map_err(|error| RuleSourceError::Cache(format!("cannot allocate HTTP body: {error}")))?;
    output.resize(start + count, 0);
    let mut filled = 0usize;
    while filled < count {
        match reader.read(&mut output[start + filled..]) {
            Ok(0) => {
                output.truncate(start);
                return Err(RuleSourceError::Cache("truncated HTTP body".into()));
            }
            Ok(got) => filled += got,
            Err(error) => {
                output.truncate(start);
                return Err(error);
            }
        }
    }
    Ok(())
}
