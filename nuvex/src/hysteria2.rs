//! Hysteria 2 (the "v4" protocol used since 2.0.0) over a single QUIC connection.
//!
//! Wire format followed from apernet/hysteria master, not from the previous
//! custom 0x01/0x02 framing in this file:
//!
//! - `PROTOCOL.md`
//! - `core/internal/protocol/proxy.go` (TCP 0x401, TCP response, UDP datagram)
//! - `core/internal/protocol/padding.go` (padding ranges and alphabet)
//! - `core/internal/protocol/http.go` (POST /auth, status 233, header names)
//! - `core/internal/frag/frag.go` (split and one-packet defragger)
//! - `core/client/client.go`, `core/client/udp.go`
//! - `core/server/server.go`, `core/server/udp.go`
//!
//! QUIC unreliable datagrams are not a byte stream. Authentication and the TCP
//! request/response are therefore carried as length-prefixed messages on one
//! bidirectional stream so they can share that stream with proxied bytes. The
//! bytes inside those messages are the official layouts. UDP uses QUIC datagrams
//! and the official fragment header. Authentication is a real HTTP/3 `POST /auth`
//! on the `h3` ALPN connection (`h3` 0.0.8 / `h3-quinn` 0.0.10 over quinn 0.11):
//! the client sends `Hysteria-Auth`, `Hysteria-CC-RX` and `Hysteria-Padding`, and
//! only status 233 is success. A wrong password is answered as an ordinary HTTP
//! 404 and the QUIC connection is closed. Password checks are constant-time. A
//! certificate that does not match `server_name` fails closed. After
//! authentication, each TCP proxy is a new bidirectional QUIC stream carrying the
//! official `0x401` request and status response, then raw proxied bytes.

use std::collections::HashMap;
use std::io::Cursor;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use quinn::crypto::rustls::{NoInitialCipherSuite, QuicClientConfig, QuicServerConfig};
use quinn::rustls::client::WebPkiServerVerifier;
use quinn::rustls::crypto::CryptoProvider;
use quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use quinn::rustls::quic::Suite;
use quinn::rustls::{ClientConfig, RootCertStore, ServerConfig as RustlsServerConfig};
use quinn::{
    ClientConfig as QuinnClientConfig, Connection, Endpoint, RecvStream, SendDatagramError,
    SendStream, ServerConfig, TransportConfig, VarInt,
};
use rustls_pemfile::{certs, private_key};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

/// HTTP/3 ALPN negotiated by official Hysteria clients.
pub const ALPN_H3: &[u8] = b"h3";

pub const URL_HOST: &str = "hysteria";
pub const URL_PATH: &str = "/auth";
pub const HEADER_AUTH: &str = "hysteria-auth";
pub const HEADER_UDP: &str = "hysteria-udp";
pub const HEADER_CC_RX: &str = "hysteria-cc-rx";
pub const HEADER_PADDING: &str = "hysteria-padding";

/// `protocol.StatusAuthOK`. Any other status is authentication failure.
pub const STATUS_AUTH_OK: u16 = 233;

/// TCPRequest ID. On the wire this is the two-byte QUIC varint `0x4401`.
pub const FRAME_TYPE_TCP_REQUEST: u64 = 0x401;
pub const TCP_STATUS_OK: u8 = 0x00;
pub const TCP_STATUS_ERROR: u8 = 0x01;

/// HTTP/3 close codes used by the official client and server.
pub const CLOSE_OK: u64 = 0x100;
pub const CLOSE_PROTOCOL_ERROR: u64 = 0x101;

/// Bounds copied from `proxy.go`.
pub const MAX_ADDRESS_LENGTH: usize = 2048;
pub const MAX_MESSAGE_LENGTH: usize = 2048;
pub const MAX_PADDING_LENGTH: usize = 4096;
pub const MAX_DATAGRAM_FRAME_SIZE: usize = 1200;
pub const MAX_UDP_SIZE: usize = 4096;
pub const MAX_UDP_FRAGMENTS: usize = 255;
pub const MAX_CONCURRENT_STREAMS: u32 = 256;
pub const MAX_UDP_SESSIONS: usize = 256;

/// Bound for one handshake or accept step. A stuck HTTP/3 driver must fail the
/// test instead of waiting for the CI job to be cancelled.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Half-open padding ranges from `padding.go`: `[min, max)`.
pub const AUTH_PADDING_MIN: usize = 256;
pub const AUTH_PADDING_MAX: usize = 2048;
pub const TCP_REQUEST_PADDING_MIN: usize = 64;
pub const TCP_REQUEST_PADDING_MAX: usize = 512;
pub const TCP_RESPONSE_PADDING_MIN: usize = 128;
pub const TCP_RESPONSE_PADDING_MAX: usize = 1024;

const PADDING_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

const QPACK_AUTHORITY: u64 = 0;
const QPACK_PATH: u64 = 1;
const QPACK_METHOD_POST: u64 = 20;
const QPACK_SCHEME_HTTPS: u64 = 23;
const QPACK_STATUS_200: u64 = 25;

const MSG_TCP_REQUEST: u8 = 0x03;
const MSG_TCP_RESPONSE: u8 = 0x04;
const MSG_TCP_PAYLOAD: u8 = 0x05;

#[derive(Debug)]
pub enum Hy2Error {
    Protocol(String),
    Auth,
    Tls(String),
    Io(String),
    Closed,
    UdpDisabled,
    Limit(String),
    /// A handshake or accept wait exceeded its bound and named the step.
    Timeout(String),
}

impl std::fmt::Display for Hy2Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Hy2Error::Protocol(message) => write!(f, "hysteria2 protocol: {message}"),
            Hy2Error::Auth => write!(f, "hysteria2 authentication failed"),
            Hy2Error::Tls(message) => write!(f, "hysteria2 tls: {message}"),
            Hy2Error::Io(message) => write!(f, "hysteria2 io: {message}"),
            Hy2Error::Closed => write!(f, "hysteria2 connection closed"),
            Hy2Error::UdpDisabled => write!(f, "hysteria2 udp relay is disabled"),
            Hy2Error::Limit(message) => write!(f, "hysteria2 limit: {message}"),
            Hy2Error::Timeout(step) => write!(f, "hysteria2 timed out during {step}"),
        }
    }
}

impl std::error::Error for Hy2Error {}

pub type Hy2Result<T> = Result<T, Hy2Error>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthRequest {
    pub auth: String,
    /// Client receive rate, bytes/second. `0` asks the peer to detect bandwidth.
    pub rx: u64,
    pub padding: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthResponse {
    pub udp_enabled: bool,
    /// Server receive rate. `0` means unlimited when `rx_auto` is false.
    pub rx: u64,
    /// Server sent the literal `auto`.
    pub rx_auto: bool,
    pub padding: Vec<u8>,
}

/// TCP request after the `0x401` type varint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TcpRequest {
    pub address: String,
    pub padding: Vec<u8>,
}

/// TCP response. `ok` is status byte `0x00`; `false` is `0x01`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TcpResponse {
    pub ok: bool,
    pub message: String,
    pub padding: Vec<u8>,
}

/// One QUIC datagram, fragmented or not.
///
/// ```text
/// uint32 session_id | uint16 packet_id | uint8 frag_id | uint8 frag_count
/// varint address_length | address (host:port) | payload
/// ```
///
/// `frag_count == 1` means the datagram is complete. Packet id and fragment id
/// are then ignored by the defragger.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UdpMessage {
    pub session_id: u32,
    pub packet_id: u16,
    pub frag_id: u8,
    pub frag_count: u8,
    pub address: String,
    pub data: Vec<u8>,
}

impl UdpMessage {
    pub fn header_size(&self) -> usize {
        8 + varint_len(self.address.len() as u64) + self.address.len()
    }

    pub fn size(&self) -> usize {
        self.header_size() + self.data.len()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UdpDatagram {
    pub session_id: u32,
    pub address: String,
    pub data: Vec<u8>,
}

pub fn encode_varint(value: u64, out: &mut Vec<u8>) -> Hy2Result<()> {
    if value <= 63 {
        out.push(value as u8);
    } else if value <= 16_383 {
        let hi = ((value >> 8) as u8) | 0x40;
        out.extend_from_slice(&[hi, value as u8]);
    } else if value <= 1_073_741_823 {
        out.push(((value >> 24) as u8) | 0x80);
        out.push((value >> 16) as u8);
        out.push((value >> 8) as u8);
        out.push(value as u8);
    } else if value <= 4_611_686_018_427_387_903 {
        out.push(((value >> 56) as u8) | 0xc0);
        out.push((value >> 48) as u8);
        out.push((value >> 40) as u8);
        out.push((value >> 32) as u8);
        out.push((value >> 24) as u8);
        out.push((value >> 16) as u8);
        out.push((value >> 8) as u8);
        out.push(value as u8);
    } else {
        return Err(Hy2Error::Protocol("varint does not fit in 62 bits".into()));
    }
    Ok(())
}

pub fn varint_len(value: u64) -> usize {
    if value <= 63 {
        1
    } else if value <= 16_383 {
        2
    } else if value <= 1_073_741_823 {
        4
    } else {
        8
    }
}

pub fn decode_varint(input: &[u8]) -> Hy2Result<(u64, usize)> {
    if input.is_empty() {
        return Err(Hy2Error::Protocol("truncated varint".into()));
    }
    let length = 1usize << (input[0] >> 6);
    if input.len() < length {
        return Err(Hy2Error::Protocol("truncated varint".into()));
    }
    let mut value = u64::from(input[0] & 0x3f);
    for byte in &input[1..length] {
        value = (value << 8) | u64::from(*byte);
    }
    Ok((value, length))
}

fn take_varint(input: &mut &[u8]) -> Hy2Result<u64> {
    let (value, consumed) = decode_varint(input)?;
    *input = &input[consumed..];
    Ok(value)
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Hy2Result<()> {
    if bytes.len() > MAX_PADDING_LENGTH {
        return Err(Hy2Error::Protocol("padding exceeds 4096 bytes".into()));
    }
    encode_varint(bytes.len() as u64, out)?;
    out.extend_from_slice(bytes);
    Ok(())
}

pub fn random_padding(min: usize, max: usize) -> Vec<u8> {
    let span = max.saturating_sub(min).max(1);
    let mut seed = rand_u64();
    let length = min + (seed as usize % span);
    let mut out = vec![0u8; length];
    for byte in &mut out {
        seed = seed
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(0x1405_7B7E_F767_814F);
        *byte = PADDING_CHARS[((seed >> 33) as usize) % PADDING_CHARS.len()];
    }
    out
}

fn rand_u64() -> u64 {
    let mut bytes = [0u8; 8];
    if rand::RngCore::try_fill_bytes(&mut rand::rngs::OsRng, &mut bytes).is_err() {
        let ticks = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0xA5A5_A5A5_A5A5_A5A5);
        bytes = ticks.to_le_bytes();
    }
    u64::from_le_bytes(bytes)
}

/// Compare passwords without returning on the first mismatched byte.
pub fn passwords_equal(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut diff = left.len() ^ right.len();
    let length = left.len().max(right.len());
    for index in 0..length {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

pub fn encode_tcp_request(request: &TcpRequest) -> Hy2Result<Vec<u8>> {
    validate_address(&request.address, MAX_ADDRESS_LENGTH)?;
    let mut out = Vec::with_capacity(16 + request.address.len() + request.padding.len());
    encode_varint(FRAME_TYPE_TCP_REQUEST, &mut out)?;
    encode_varint(request.address.len() as u64, &mut out)?;
    out.extend_from_slice(request.address.as_bytes());
    push_bytes(&mut out, &request.padding)?;
    Ok(out)
}

pub fn decode_tcp_request(bytes: &[u8]) -> Hy2Result<TcpRequest> {
    let mut input = bytes;
    let frame = take_varint(&mut input)?;
    if frame != FRAME_TYPE_TCP_REQUEST {
        return Err(Hy2Error::Protocol(format!("unknown frame type {frame:#x}")));
    }
    decode_tcp_request_body(input)
}

pub fn decode_tcp_request_body(mut input: &[u8]) -> Hy2Result<TcpRequest> {
    let address_len = take_varint(&mut input)? as usize;
    if address_len == 0 || address_len > MAX_ADDRESS_LENGTH {
        return Err(Hy2Error::Protocol("invalid address length".into()));
    }
    if input.len() < address_len {
        return Err(Hy2Error::Protocol("truncated tcp request address".into()));
    }
    let address = utf8(&input[..address_len])?;
    input = &input[address_len..];
    let padding_len = take_varint(&mut input)? as usize;
    if padding_len > MAX_PADDING_LENGTH {
        return Err(Hy2Error::Protocol("invalid padding length".into()));
    }
    if input.len() < padding_len {
        return Err(Hy2Error::Protocol("truncated tcp request padding".into()));
    }
    let padding = input[..padding_len].to_vec();
    if padding_len != input.len() {
        return Err(Hy2Error::Protocol("trailing tcp request data".into()));
    }
    Ok(TcpRequest { address, padding })
}

pub fn encode_tcp_response(response: &TcpResponse) -> Hy2Result<Vec<u8>> {
    if response.message.len() > MAX_MESSAGE_LENGTH {
        return Err(Hy2Error::Protocol("invalid message length".into()));
    }
    let mut out = Vec::with_capacity(16 + response.message.len() + response.padding.len());
    out.push(if response.ok {
        TCP_STATUS_OK
    } else {
        TCP_STATUS_ERROR
    });
    encode_varint(response.message.len() as u64, &mut out)?;
    out.extend_from_slice(response.message.as_bytes());
    push_bytes(&mut out, &response.padding)?;
    Ok(out)
}

pub fn decode_tcp_response(bytes: &[u8]) -> Hy2Result<TcpResponse> {
    if bytes.is_empty() {
        return Err(Hy2Error::Protocol("truncated tcp response".into()));
    }
    let ok = match bytes[0] {
        TCP_STATUS_OK => true,
        TCP_STATUS_ERROR => false,
        other => return Err(Hy2Error::Protocol(format!("unknown tcp status {other:#x}"))),
    };
    let mut input = &bytes[1..];
    let message_len = take_varint(&mut input)? as usize;
    if message_len > MAX_MESSAGE_LENGTH {
        return Err(Hy2Error::Protocol("invalid message length".into()));
    }
    if input.len() < message_len {
        return Err(Hy2Error::Protocol("truncated tcp response message".into()));
    }
    let message = utf8(&input[..message_len])?;
    input = &input[message_len..];
    let padding_len = take_varint(&mut input)? as usize;
    if padding_len > MAX_PADDING_LENGTH {
        return Err(Hy2Error::Protocol("invalid padding length".into()));
    }
    if input.len() < padding_len {
        return Err(Hy2Error::Protocol("truncated tcp response padding".into()));
    }
    let padding = input[..padding_len].to_vec();
    if padding_len != input.len() {
        return Err(Hy2Error::Protocol("trailing tcp response data".into()));
    }
    Ok(TcpResponse {
        ok,
        message,
        padding,
    })
}

pub fn encode_udp_message(message: &UdpMessage) -> Hy2Result<Vec<u8>> {
    validate_address(&message.address, MAX_MESSAGE_LENGTH)?;
    if message.frag_count == 0 || message.frag_id >= message.frag_count {
        return Err(Hy2Error::Protocol("fragment id out of range".into()));
    }
    if message.data.is_empty() || message.data.len() > MAX_UDP_SIZE {
        return Err(Hy2Error::Protocol("invalid udp payload length".into()));
    }
    let mut out = Vec::with_capacity(message.size());
    out.extend_from_slice(&message.session_id.to_be_bytes());
    out.extend_from_slice(&message.packet_id.to_be_bytes());
    out.push(message.frag_id);
    out.push(message.frag_count);
    encode_varint(message.address.len() as u64, &mut out)?;
    out.extend_from_slice(message.address.as_bytes());
    out.extend_from_slice(&message.data);
    Ok(out)
}

pub fn decode_udp_message(bytes: &[u8]) -> Hy2Result<UdpMessage> {
    if bytes.len() < 8 {
        return Err(Hy2Error::Protocol("truncated udp message".into()));
    }
    let session_id = u32::from_be_bytes(bytes[0..4].try_into().unwrap());
    let packet_id = u16::from_be_bytes(bytes[4..6].try_into().unwrap());
    let frag_id = bytes[6];
    let frag_count = bytes[7];
    let mut rest = &bytes[8..];
    let address_len = take_varint(&mut rest)? as usize;
    // proxy.go uses `<=` so a datagram with no payload byte is rejected.
    if address_len == 0 || address_len > MAX_MESSAGE_LENGTH || rest.len() <= address_len {
        return Err(Hy2Error::Protocol("invalid udp address or payload".into()));
    }
    let address = utf8(&rest[..address_len])?;
    let data = rest[address_len..].to_vec();
    if data.len() > MAX_UDP_SIZE {
        return Err(Hy2Error::Protocol("udp payload exceeds 4096 bytes".into()));
    }
    if frag_count == 0 || frag_id >= frag_count {
        return Err(Hy2Error::Protocol("fragment id out of range".into()));
    }
    Ok(UdpMessage {
        session_id,
        packet_id,
        frag_id,
        frag_count,
        address,
        data,
    })
}

/// Split one datagram into pieces of at most `max_size` bytes.
/// `None` means the header does not fit or the split would exceed 255 fragments.
pub fn fragment_udp_message(message: &UdpMessage, max_size: usize) -> Option<Vec<UdpMessage>> {
    if message.size() <= max_size {
        return Some(vec![message.clone()]);
    }
    let header = message.header_size();
    if max_size <= header {
        return None;
    }
    let max_payload = max_size - header;
    let count = message.data.len().div_ceil(max_payload);
    if count == 0 || count > MAX_UDP_FRAGMENTS {
        return None;
    }
    Some(
        message
            .data
            .chunks(max_payload)
            .enumerate()
            .map(|(index, chunk)| UdpMessage {
                session_id: message.session_id,
                packet_id: message.packet_id,
                frag_id: index as u8,
                frag_count: count as u8,
                address: message.address.clone(),
                data: chunk.to_vec(),
            })
            .collect(),
    )
}

#[derive(Debug)]
struct PartialPacket {
    packet_id: u16,
    slots: Vec<Option<Vec<u8>>>,
    filled: u8,
    size: usize,
}

/// Per-session reassembly. A different packet id or fragment count discards the
/// previous partial packet, matching `frag.Defragger`.
#[derive(Debug, Default)]
pub struct Defragger {
    current: Option<PartialPacket>,
}

impl Defragger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, message: UdpMessage) -> Hy2Result<Option<UdpDatagram>> {
        if message.frag_count <= 1 {
            return Ok(Some(UdpDatagram {
                session_id: message.session_id,
                address: message.address,
                data: message.data,
            }));
        }
        if message.frag_id >= message.frag_count {
            return Ok(None);
        }
        let restart = match &self.current {
            Some(current) => {
                current.packet_id != message.packet_id
                    || current.slots.len() != usize::from(message.frag_count)
            }
            None => true,
        };
        if restart {
            let mut slots = vec![None; usize::from(message.frag_count)];
            let size = message.data.len();
            slots[usize::from(message.frag_id)] = Some(message.data);
            self.current = Some(PartialPacket {
                packet_id: message.packet_id,
                slots,
                filled: 1,
                size,
            });
            return Ok(None);
        }
        let current = self
            .current
            .as_mut()
            .expect("restart false implies current");
        let index = usize::from(message.frag_id);
        if current.slots[index].is_some() {
            return Ok(None);
        }
        current.size += message.data.len();
        if current.size > MAX_UDP_SIZE {
            self.current = None;
            return Err(Hy2Error::Protocol(
                "reassembled udp payload exceeds 4096 bytes".into(),
            ));
        }
        current.slots[index] = Some(message.data);
        current.filled = current.filled.saturating_add(1);
        if usize::from(current.filled) != current.slots.len() {
            return Ok(None);
        }
        let mut data = Vec::with_capacity(current.size);
        for slot in &mut current.slots {
            data.extend_from_slice(slot.take().unwrap_or_default().as_slice());
        }
        self.current = None;
        Ok(Some(UdpDatagram {
            session_id: message.session_id,
            address: message.address,
            data,
        }))
    }
}

pub fn split_host_port(address: &str) -> Hy2Result<(String, u16)> {
    let (host, port) = address
        .rsplit_once(':')
        .ok_or_else(|| Hy2Error::Protocol("address is missing port".into()))?;
    let host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty() {
        return Err(Hy2Error::Protocol("empty host".into()));
    }
    let port = port
        .parse::<u16>()
        .map_err(|_| Hy2Error::Protocol("invalid port".into()))?;
    Ok((host.to_owned(), port))
}

pub fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn validate_address(address: &str, max: usize) -> Hy2Result<()> {
    if address.is_empty() || address.len() > max || address.as_bytes().contains(&0) {
        return Err(Hy2Error::Protocol("invalid address length".into()));
    }
    Ok(())
}

fn utf8(bytes: &[u8]) -> Hy2Result<String> {
    std::str::from_utf8(bytes)
        .map(|value| value.to_owned())
        .map_err(|_| Hy2Error::Protocol("field is not UTF-8".into()))
}

fn encode_prefix(prefix: u8, mut value: u64, out: &mut Vec<u8>) {
    let max = (1u64 << prefix) - 1;
    if value < max {
        if let Some(last) = out.last_mut() {
            *last |= value as u8;
        }
        return;
    }
    if let Some(last) = out.last_mut() {
        *last |= max as u8;
    }
    value -= max;
    while value >= 128 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn encode_indexed_static(index: u64, out: &mut Vec<u8>) {
    out.push(0xc0);
    encode_prefix(6, index, out);
}

fn encode_name_ref(index: u64, value: &str, out: &mut Vec<u8>) {
    // Literal field line with name reference: 01, N=1, T=1, 4-bit index.
    out.push(0x70);
    encode_prefix(4, index, out);
    out.push(0x00);
    encode_prefix(7, value.len() as u64, out);
    out.extend_from_slice(value.as_bytes());
}

fn encode_literal(name: &str, value: &str, out: &mut Vec<u8>) {
    // Literal field line with literal name: 001, N=1, H=0, 3-bit name length.
    out.push(0x30);
    encode_prefix(3, name.len() as u64, out);
    out.extend_from_slice(name.as_bytes());
    out.push(0x00);
    encode_prefix(7, value.len() as u64, out);
    out.extend_from_slice(value.as_bytes());
}

fn field_section(write: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut body = Vec::new();
    write(&mut body);
    let mut out = Vec::with_capacity(2 + body.len());
    // Required Insert Count 0, Base 0 with S=0 and Delta Base 0.
    out.push(0x00);
    out.push(0x00);
    out.extend(body);
    out
}

pub fn encode_auth_request_headers(request: &AuthRequest) -> Vec<u8> {
    let padding = bytes_as_latin1(&request.padding);
    field_section(|out| {
        encode_indexed_static(QPACK_METHOD_POST, out);
        encode_indexed_static(QPACK_SCHEME_HTTPS, out);
        encode_name_ref(QPACK_PATH, URL_PATH, out);
        encode_name_ref(QPACK_AUTHORITY, URL_HOST, out);
        encode_literal(HEADER_AUTH, &request.auth, out);
        encode_literal(HEADER_CC_RX, &request.rx.to_string(), out);
        encode_literal(HEADER_PADDING, &padding, out);
    })
}

pub fn encode_auth_response_headers(response: &AuthResponse) -> Vec<u8> {
    let padding = bytes_as_latin1(&response.padding);
    let rx = if response.rx_auto {
        "auto".to_owned()
    } else {
        response.rx.to_string()
    };
    let udp = if response.udp_enabled {
        "true"
    } else {
        "false"
    };
    field_section(|out| {
        encode_name_ref(QPACK_STATUS_200, &STATUS_AUTH_OK.to_string(), out);
        encode_literal(HEADER_UDP, udp, out);
        encode_literal(HEADER_CC_RX, &rx, out);
        encode_literal(HEADER_PADDING, &padding, out);
    })
}

pub fn encode_headers_frame(section: &[u8]) -> Hy2Result<Vec<u8>> {
    let mut out = Vec::with_capacity(8 + section.len());
    encode_varint(0x01, &mut out)?;
    encode_varint(section.len() as u64, &mut out)?;
    out.extend_from_slice(section);
    Ok(out)
}

fn decode_prefix(prefix: u8, input: &mut &[u8]) -> Hy2Result<u64> {
    if input.is_empty() {
        return Err(Hy2Error::Protocol("truncated qpack integer".into()));
    }
    let max = (1u64 << prefix) - 1;
    let mut value = u64::from(input[0] & max as u8);
    *input = &input[1..];
    if value < max {
        return Ok(value);
    }
    let mut shift = 0u32;
    loop {
        if input.is_empty() {
            return Err(Hy2Error::Protocol("truncated qpack integer".into()));
        }
        let byte = input[0];
        *input = &input[1..];
        value = value
            .checked_add(
                u64::from(byte & 0x7f)
                    .checked_shl(shift)
                    .unwrap_or(u64::MAX),
            )
            .ok_or_else(|| Hy2Error::Protocol("qpack integer overflow".into()))?;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift = shift.saturating_add(7);
        if shift > 56 {
            return Err(Hy2Error::Protocol("qpack integer overflow".into()));
        }
    }
}

fn decode_raw_string(prefix: u8, input: &mut &[u8]) -> Hy2Result<String> {
    if input.is_empty() {
        return Err(Hy2Error::Protocol("truncated qpack string".into()));
    }
    if input[0] & 0x80 != 0 {
        return Err(Hy2Error::Protocol(
            "huffman qpack strings are not accepted".into(),
        ));
    }
    let length = decode_prefix(prefix, input)? as usize;
    if length > 8192 || input.len() < length {
        return Err(Hy2Error::Protocol("invalid qpack string".into()));
    }
    let text = utf8(&input[..length])?;
    *input = &input[length..];
    Ok(text)
}

pub fn decode_field_section(mut input: &[u8]) -> Hy2Result<Vec<(String, String)>> {
    let required = take_varint(&mut input)?;
    let _base = take_varint(&mut input)?;
    if required != 0 {
        return Err(Hy2Error::Protocol("dynamic table is not used".into()));
    }
    let mut fields = Vec::new();
    while !input.is_empty() {
        let lead = input[0];
        if lead & 0x80 != 0 {
            let index = decode_prefix(6, &mut input)?;
            if lead & 0x40 == 0 {
                return Err(Hy2Error::Protocol("dynamic table reference".into()));
            }
            let (name, value) = static_field(index)?;
            fields.push((name, value));
        } else if lead & 0xc0 == 0x40 {
            let index = decode_prefix(4, &mut input)?;
            if lead & 0x10 == 0 {
                return Err(Hy2Error::Protocol("dynamic table name".into()));
            }
            let (name, _) = static_field(index)?;
            fields.push((name, decode_raw_string(7, &mut input)?));
        } else if lead & 0xe0 == 0x20 {
            let name = decode_raw_string(3, &mut input)?.to_ascii_lowercase();
            fields.push((name, decode_raw_string(7, &mut input)?));
        } else {
            return Err(Hy2Error::Protocol("unsupported qpack field line".into()));
        }
    }
    Ok(fields)
}

fn static_field(index: u64) -> Hy2Result<(String, String)> {
    let pair = match index {
        0 => (":authority", ""),
        1 => (":path", "/"),
        17 => (":method", "GET"),
        20 => (":method", "POST"),
        23 => (":scheme", "https"),
        25 => (":status", "200"),
        27 => (":status", "404"),
        _ => {
            return Err(Hy2Error::Protocol(format!(
                "unsupported static index {index}"
            )))
        }
    };
    Ok((pair.0.to_owned(), pair.1.to_owned()))
}

fn bytes_as_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| char::from(*byte)).collect()
}

pub fn auth_request_from_fields(fields: &[(String, String)]) -> Hy2Result<AuthRequest> {
    let map = field_map(fields);
    if map.get(":method").map(String::as_str) != Some("POST")
        || map.get(":scheme").map(String::as_str) != Some("https")
        || map.get(":path").map(String::as_str) != Some(URL_PATH)
        || map.get(":authority").map(String::as_str) != Some(URL_HOST)
    {
        return Err(Hy2Error::Auth);
    }
    Ok(AuthRequest {
        auth: map.get(HEADER_AUTH).cloned().unwrap_or_default(),
        rx: map
            .get(HEADER_CC_RX)
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        padding: map
            .get(HEADER_PADDING)
            .cloned()
            .unwrap_or_default()
            .into_bytes(),
    })
}

pub fn auth_response_from_fields(fields: &[(String, String)]) -> Hy2Result<AuthResponse> {
    let map = field_map(fields);
    let status = map
        .get(":status")
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);
    if status != STATUS_AUTH_OK {
        return Err(Hy2Error::Auth);
    }
    let udp_enabled = matches!(
        map.get(HEADER_UDP).map(String::as_str),
        Some("true") | Some("1")
    );
    let rx_text = map.get(HEADER_CC_RX).map(String::as_str).unwrap_or("0");
    let (rx_auto, rx) = if rx_text == "auto" {
        (true, 0)
    } else {
        (false, rx_text.parse::<u64>().unwrap_or(0))
    };
    Ok(AuthResponse {
        udp_enabled,
        rx,
        rx_auto,
        padding: map
            .get(HEADER_PADDING)
            .cloned()
            .unwrap_or_default()
            .into_bytes(),
    })
}

fn field_map(fields: &[(String, String)]) -> HashMap<String, String> {
    fields
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect()
}

fn quic_transport() -> Arc<TransportConfig> {
    let mut transport = TransportConfig::default();
    let _ = transport
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_CONCURRENT_STREAMS))
        // HTTP/3 needs three unidirectional streams (control, QPACK encoder,
        // QPACK decoder) and h3 0.0.8 opens one more reserved grease stream.
        // Zero here makes `h3::client::new` wait forever on `poll_open_send`,
        // because the peer never grants the credit.
        .max_concurrent_uni_streams(VarInt::from_u32(8))
        .datagram_receive_buffer_size(Some(MAX_UDP_SIZE * 32))
        .datagram_send_buffer_size(1024 * 1024)
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .max_idle_timeout(Some(
            Duration::from_secs(60).try_into().expect("idle timeout"),
        ));
    Arc::new(transport)
}

fn ring_provider() -> Arc<CryptoProvider> {
    // rustls 0.23 marks the ring provider deprecated because it has no
    // post-quantum key exchange. Hysteria2 still needs this provider: the
    // locked quinn 0.11 build is configured with rustls-ring, and switching
    // the TLS stack is outside this protocol change.
    #[allow(deprecated)]
    Arc::new(quinn::rustls::crypto::ring::default_provider())
}

fn initial_suite(provider: &CryptoProvider) -> Hy2Result<Suite> {
    provider
        .cipher_suites
        .iter()
        .find_map(|suite| {
            let tls13 = suite.tls13()?;
            if tls13.common.suite == quinn::rustls::CipherSuite::TLS13_AES_128_GCM_SHA256 {
                tls13.quic_suite()
            } else {
                None
            }
        })
        .ok_or_else(|| Hy2Error::Tls("ring provider has no AES-128-GCM QUIC suite".into()))
}

fn client_tls(
    server_name: &str,
    insecure_root: Option<CertificateDer<'static>>,
) -> Hy2Result<ClientConfig> {
    ServerName::try_from(server_name.to_owned())
        .map_err(|_| Hy2Error::Tls(format!("invalid server name {server_name}")))?;
    let builder = ClientConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&quinn::rustls::version::TLS13])
        .map_err(|error| Hy2Error::Tls(error.to_string()))?;
    let mut config = if let Some(root) = insecure_root {
        let mut roots = RootCertStore::empty();
        let (valid, invalid) = roots.add_parsable_certificates([root]);
        if valid != 1 || invalid != 0 {
            return Err(Hy2Error::Tls("test root certificate rejected".into()));
        }
        let verifier =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), ring_provider())
                .build()
                .map_err(|error| Hy2Error::Tls(error.to_string()))?;
        builder
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth()
    } else {
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    config.alpn_protocols = vec![ALPN_H3.to_vec()];
    config.enable_early_data = true;
    Ok(config)
}

fn quic_client(crypto: ClientConfig) -> Hy2Result<QuinnClientConfig> {
    let suite = initial_suite(crypto.crypto_provider())?;
    let crypto = QuicClientConfig::with_initial(Arc::new(crypto), suite).map_err(cipher_err)?;
    let mut config = QuinnClientConfig::new(Arc::new(crypto));
    config.transport_config(quic_transport());
    Ok(config)
}

fn cipher_err(error: NoInitialCipherSuite) -> Hy2Error {
    Hy2Error::Tls(error.to_string())
}

fn load_certs(pem: &[u8]) -> Hy2Result<Vec<CertificateDer<'static>>> {
    let chain = certs(&mut Cursor::new(pem))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io_err)?;
    if chain.is_empty() {
        return Err(Hy2Error::Tls("certificate pem is empty".into()));
    }
    Ok(chain)
}

fn load_key(pem: &[u8]) -> Hy2Result<PrivateKeyDer<'static>> {
    private_key(&mut Cursor::new(pem))
        .map_err(io_err)?
        .ok_or_else(|| Hy2Error::Tls("private key pem is empty".into()))
}

fn server_tls(cert_pem: &[u8], key_pem: &[u8]) -> Hy2Result<ServerConfig> {
    let mut crypto = RustlsServerConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&quinn::rustls::version::TLS13])
        .map_err(|error| Hy2Error::Tls(error.to_string()))?
        .with_no_client_auth()
        .with_single_cert(load_certs(cert_pem)?, load_key(key_pem)?)
        .map_err(|error| Hy2Error::Tls(error.to_string()))?;
    crypto.alpn_protocols = vec![ALPN_H3.to_vec()];
    crypto.max_early_data_size = u32::MAX;
    let suite = initial_suite(crypto.crypto_provider())?;
    let crypto = QuicServerConfig::with_initial(Arc::new(crypto), suite).map_err(cipher_err)?;
    let mut config = ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(quic_transport());
    Ok(config)
}

async fn write_msg(send: &mut SendStream, kind: u8, payload: &[u8]) -> Hy2Result<()> {
    let mut framed = Vec::with_capacity(1 + 8 + payload.len());
    framed.push(kind);
    encode_varint(payload.len() as u64, &mut framed)?;
    framed.extend_from_slice(payload);
    send.write_all(&framed)
        .await
        .map_err(|error| Hy2Error::Io(error.to_string()))
}

async fn read_msg(recv: &mut RecvStream, max_len: usize) -> Hy2Result<(u8, Vec<u8>)> {
    let mut kind = [0u8; 1];
    read_exact(recv, &mut kind).await?;
    let mut first = [0u8; 1];
    read_exact(recv, &mut first).await?;
    let length_len = 1usize << (first[0] >> 6);
    let mut encoded = vec![0u8; length_len];
    encoded[0] = first[0];
    if length_len > 1 {
        read_exact(recv, &mut encoded[1..]).await?;
    }
    let (length, _) = decode_varint(&encoded)?;
    if length as usize > max_len {
        return Err(Hy2Error::Limit(format!("frame is {length} bytes")));
    }
    let mut payload = vec![0u8; length as usize];
    if !payload.is_empty() {
        read_exact(recv, &mut payload).await?;
    }
    Ok((kind[0], payload))
}

async fn read_exact(recv: &mut RecvStream, buf: &mut [u8]) -> Hy2Result<()> {
    recv.read_exact(buf).await.map_err(|_| Hy2Error::Closed)
}

fn io_err(error: impl std::fmt::Display) -> Hy2Error {
    Hy2Error::Io(error.to_string())
}

fn tls_failure(error: impl std::fmt::Display) -> Hy2Error {
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("certificate")
        || lower.contains("unknownissuer")
        || lower.contains("notvalidforname")
        || lower.contains("invalidpeername")
        || lower.contains("server name")
    {
        Hy2Error::Tls(text)
    } else {
        Hy2Error::Io(text)
    }
}

pub struct TcpStream {
    send: SendStream,
    recv: RecvStream,
    pending: Vec<u8>,
}

impl TcpStream {
    pub async fn write_all(&mut self, bytes: &[u8]) -> Hy2Result<()> {
        if bytes.len() > 64 * 1024 {
            return Err(Hy2Error::Limit("tcp write exceeds 65536 bytes".into()));
        }
        write_msg(&mut self.send, MSG_TCP_PAYLOAD, bytes).await
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> Hy2Result<usize> {
        self.pull_payload(buf).await
    }

    async fn pull_payload(&mut self, buf: &mut [u8]) -> Hy2Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pending.is_empty() {
            let (kind, payload) = read_msg(&mut self.recv, 64 * 1024).await?;
            if kind != MSG_TCP_PAYLOAD {
                return Err(Hy2Error::Protocol(format!(
                    "unexpected tcp frame {kind:#x}"
                )));
            }
            self.pending = payload;
        }
        let amount = buf.len().min(self.pending.len());
        buf[..amount].copy_from_slice(&self.pending[..amount]);
        self.pending.drain(..amount);
        Ok(amount)
    }

    pub async fn shutdown(&mut self) -> Hy2Result<()> {
        self.send.finish().map_err(|_| Hy2Error::Closed)?;
        Ok(())
    }
}

pub struct UdpAssociation {
    session_id: u32,
    outbound: mpsc::Sender<UdpDatagram>,
    inbound: AsyncMutex<mpsc::Receiver<UdpDatagram>>,
}

impl UdpAssociation {
    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    pub async fn send_to(&self, host: &str, port: u16, payload: &[u8]) -> Hy2Result<()> {
        if payload.is_empty() || payload.len() > MAX_UDP_SIZE {
            return Err(Hy2Error::Protocol("invalid udp payload length".into()));
        }
        self.outbound
            .send(UdpDatagram {
                session_id: self.session_id,
                address: join_host_port(host, port),
                data: payload.to_vec(),
            })
            .await
            .map_err(|_| Hy2Error::Closed)
    }

    pub async fn recv(&self) -> Hy2Result<UdpDatagram> {
        self.inbound
            .lock()
            .await
            .recv()
            .await
            .ok_or(Hy2Error::Closed)
    }
}

struct ClientInner {
    connection: Connection,
    next_session: AtomicU32,
    udp_enabled: AtomicBool,
    outbound: mpsc::Sender<UdpDatagram>,
    sessions: Mutex<HashMap<u32, mpsc::Sender<UdpDatagram>>>,
    defraggers: Mutex<HashMap<u32, Defragger>>,
    /// Ends the HTTP/3 driver. Dropping `SendRequest` alone is not enough: h3
    /// 0.0.8 only reads the peer control stream inside `Connection::poll_close`.
    http_driver: tokio::task::JoinHandle<()>,
}

pub struct Hy2Client {
    inner: Arc<ClientInner>,
}

impl Hy2Client {
    pub fn udp_enabled(&self) -> bool {
        self.inner.udp_enabled.load(Ordering::Relaxed)
    }

    pub fn remote_address(&self) -> SocketAddr {
        self.inner.connection.remote_address()
    }

    pub async fn open_tcp(&self, host: &str, port: u16) -> Hy2Result<TcpStream> {
        let (mut send, mut recv) = self.inner.connection.open_bi().await.map_err(io_err)?;
        let request = TcpRequest {
            address: join_host_port(host, port),
            padding: random_padding(TCP_REQUEST_PADDING_MIN, TCP_REQUEST_PADDING_MAX),
        };
        write_msg(&mut send, MSG_TCP_REQUEST, &encode_tcp_request(&request)?).await?;
        let (kind, payload) =
            read_msg(&mut recv, MAX_MESSAGE_LENGTH + MAX_PADDING_LENGTH + 32).await?;
        if kind != MSG_TCP_RESPONSE {
            return Err(Hy2Error::Protocol("missing tcp response".into()));
        }
        let response = decode_tcp_response(&payload)?;
        if !response.ok {
            return Err(Hy2Error::Protocol(response.message));
        }
        Ok(TcpStream {
            send,
            recv,
            pending: Vec::new(),
        })
    }

    pub async fn open_udp(&self) -> Hy2Result<UdpAssociation> {
        if !self.udp_enabled() {
            return Err(Hy2Error::UdpDisabled);
        }
        let session_id = self.inner.next_session.fetch_add(1, Ordering::Relaxed);
        if session_id == 0 {
            return Err(Hy2Error::Limit("udp session ids exhausted".into()));
        }
        let (tx, rx) = mpsc::channel(64);
        {
            let mut sessions = self.inner.sessions.lock().expect("udp session map");
            if sessions.len() >= MAX_UDP_SESSIONS {
                return Err(Hy2Error::Limit("too many udp sessions".into()));
            }
            sessions.insert(session_id, tx);
        }
        Ok(UdpAssociation {
            session_id,
            outbound: self.inner.outbound.clone(),
            inbound: AsyncMutex::new(rx),
        })
    }

    pub fn close(&self) {
        self.inner.http_driver.abort();
        self.inner
            .connection
            .close(VarInt::from_u32(CLOSE_OK as u32), b"");
    }
}

pub struct ServerTcp {
    send: SendStream,
    recv: RecvStream,
    pending: Vec<u8>,
    responded: bool,
}

impl ServerTcp {
    pub async fn respond(&mut self, ok: bool, message: &str) -> Hy2Result<()> {
        if self.responded {
            return Err(Hy2Error::Protocol("tcp response already sent".into()));
        }
        if message.len() > MAX_MESSAGE_LENGTH {
            return Err(Hy2Error::Protocol("invalid message length".into()));
        }
        let response = TcpResponse {
            ok,
            message: message.to_owned(),
            padding: random_padding(TCP_RESPONSE_PADDING_MIN, TCP_RESPONSE_PADDING_MAX),
        };
        write_msg(
            &mut self.send,
            MSG_TCP_RESPONSE,
            &encode_tcp_response(&response)?,
        )
        .await?;
        self.responded = true;
        if !ok {
            let _ = self.send.finish();
        }
        Ok(())
    }

    pub async fn write_all(&mut self, bytes: &[u8]) -> Hy2Result<()> {
        if !self.responded {
            self.respond(true, "Connected").await?;
        }
        if bytes.len() > 64 * 1024 {
            return Err(Hy2Error::Limit("tcp write exceeds 65536 bytes".into()));
        }
        write_msg(&mut self.send, MSG_TCP_PAYLOAD, bytes).await
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> Hy2Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pending.is_empty() {
            let (kind, payload) = read_msg(&mut self.recv, 64 * 1024).await?;
            if kind != MSG_TCP_PAYLOAD {
                return Err(Hy2Error::Protocol("unexpected tcp payload".into()));
            }
            self.pending = payload;
        }
        let amount = buf.len().min(self.pending.len());
        buf[..amount].copy_from_slice(&self.pending[..amount]);
        self.pending.drain(..amount);
        Ok(amount)
    }
}

pub struct ServerUdp {
    session_id: u32,
    host: String,
    port: u16,
    outbound: mpsc::Sender<UdpDatagram>,
    inbound: AsyncMutex<mpsc::Receiver<UdpDatagram>>,
    pending: Arc<Mutex<HashMap<u32, Vec<UdpDatagram>>>>,
}

impl ServerUdp {
    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub async fn send(&self, payload: &[u8]) -> Hy2Result<()> {
        if payload.is_empty() || payload.len() > MAX_UDP_SIZE {
            return Err(Hy2Error::Protocol("invalid udp payload length".into()));
        }
        self.outbound
            .send(UdpDatagram {
                session_id: self.session_id,
                address: join_host_port(&self.host, self.port),
                data: payload.to_vec(),
            })
            .await
            .map_err(|_| Hy2Error::Closed)
    }

    pub async fn recv(&self) -> Hy2Result<UdpDatagram> {
        {
            let mut pending = self.pending.lock().expect("udp pending");
            if let Some(queue) = pending.get_mut(&self.session_id) {
                if !queue.is_empty() {
                    return Ok(queue.remove(0));
                }
            }
        }
        self.inbound
            .lock()
            .await
            .recv()
            .await
            .ok_or(Hy2Error::Closed)
    }
}

pub enum Accepted {
    Tcp {
        host: String,
        port: u16,
        stream: ServerTcp,
    },
    Udp {
        association: ServerUdp,
    },
}

struct ServerInner {
    password: String,
    connection: Connection,
    accept_tx: mpsc::Sender<Accepted>,
    udp_out: mpsc::Sender<UdpDatagram>,
    udp_sessions: Mutex<HashMap<u32, UdpSession>>,
    udp_pending: Arc<Mutex<HashMap<u32, Vec<UdpDatagram>>>>,
}

struct UdpSession {
    host: String,
    port: u16,
    tx: mpsc::Sender<UdpDatagram>,
    defragger: Defragger,
}

pub struct Hy2Connection {
    inner: Arc<ServerInner>,
    incoming: AsyncMutex<mpsc::Receiver<Accepted>>,
}

impl Hy2Connection {
    pub async fn accept(&self) -> Hy2Result<Accepted> {
        self.incoming
            .lock()
            .await
            .recv()
            .await
            .ok_or(Hy2Error::Closed)
    }

    pub fn close(&self) {
        self.inner
            .connection
            .close(VarInt::from_u32(CLOSE_OK as u32), b"");
    }
}

pub struct Hy2Server {
    endpoint: Endpoint,
    password: String,
}

impl Hy2Server {
    pub fn local_addr(&self) -> Hy2Result<SocketAddr> {
        self.endpoint.local_addr().map_err(io_err)
    }

    pub async fn accept(&self) -> Hy2Result<Hy2Connection> {
        let incoming = self.endpoint.accept().await.ok_or(Hy2Error::Closed)?;
        // quinn 0.11 `Incoming` is not a future: `accept()` is synchronous and
        // returns the `Connecting` future that performs the TLS handshake.
        let connection = timeout(
            "server quic handshake",
            incoming.accept().map_err(tls_failure)?,
        )
        .await?
        .map_err(tls_failure)?;
        let (accept_tx, accept_rx) = mpsc::channel(MAX_CONCURRENT_STREAMS as usize);
        let (udp_out, udp_in) = mpsc::channel(256);
        let inner = Arc::new(ServerInner {
            password: self.password.clone(),
            connection: connection.clone(),
            accept_tx,
            udp_out,
            udp_sessions: Mutex::new(HashMap::new()),
            udp_pending: Arc::new(Mutex::new(HashMap::new())),
        });
        let driver = Arc::clone(&inner);
        tokio::spawn(async move {
            if let Err(error) = drive_server(driver, udp_in).await {
                tracing::debug!(%error, "hysteria2 server connection ended");
            }
        });
        Ok(Hy2Connection {
            inner,
            incoming: AsyncMutex::new(accept_rx),
        })
    }

    pub fn close(&self) {
        self.endpoint.close(VarInt::from_u32(CLOSE_OK as u32), b"");
    }
}

pub async fn connect_client(
    addr: impl ToSocketAddrs,
    server_name: &str,
    password: &str,
    insecure_roots: Option<CertificateDer<'static>>,
) -> Hy2Result<Hy2Client> {
    let remote = addr
        .to_socket_addrs()
        .map_err(io_err)?
        .next()
        .ok_or_else(|| Hy2Error::Io("server address did not resolve".into()))?;
    let mut endpoint = Endpoint::client(SocketAddr::from(([0, 0, 0, 0], 0))).map_err(io_err)?;
    endpoint.set_default_client_config(quic_client(client_tls(server_name, insecure_roots)?)?);
    let connecting = endpoint.connect(remote, server_name).map_err(io_err)?;
    let connection = timeout("quic handshake", connecting)
        .await?
        .map_err(tls_failure)?;
    let (response, http_driver) = http3_authenticate_client(&connection, password).await?;
    let (outbound, outbound_rx) = mpsc::channel(256);
    let inner = Arc::new(ClientInner {
        connection: connection.clone(),
        next_session: AtomicU32::new(1),
        udp_enabled: AtomicBool::new(response.udp_enabled),
        outbound,
        sessions: Mutex::new(HashMap::new()),
        defraggers: Mutex::new(HashMap::new()),
        http_driver,
    });
    let driver = Arc::clone(&inner);
    tokio::spawn(async move {
        if let Err(error) = drive_client_udp(driver, outbound_rx).await {
            tracing::debug!(%error, "hysteria2 client udp loop ended");
        }
    });
    Ok(Hy2Client { inner })
}

pub async fn bind_server(
    addr: SocketAddr,
    cert_pem: &[u8],
    key_pem: &[u8],
    password: &str,
) -> Hy2Result<Hy2Server> {
    if password.is_empty() {
        return Err(Hy2Error::Auth);
    }
    let endpoint = Endpoint::server(server_tls(cert_pem, key_pem)?, addr).map_err(io_err)?;
    Ok(Hy2Server {
        endpoint,
        password: password.to_owned(),
    })
}

async fn http3_authenticate_client(
    connection: &Connection,
    password: &str,
) -> Hy2Result<(AuthResponse, tokio::task::JoinHandle<()>)> {
    let quic = h3_quinn::Connection::new(connection.clone());
    // h3 0.0.8 (`client/builder.rs`) returns the driver as `Connection` and the
    // request handle separately. `Connection::poll_close` is what accepts the
    // peer's unidirectional control stream and stores SETTINGS
    // (`connection.rs` `poll_control`). Dropping that half leaves the server
    // blocked in `Connection::accept` (`server/connection.rs`
    // `poll_accept_request_stream_internal` polls the control stream first),
    // so `recv_response` never sees status 233 or the 404.
    let (driver, mut sender) = timeout("http3 client setup", h3::client::new(quic))
        .await?
        .map_err(h3_err)?;
    // Dropping the last `SendRequest` makes h3 close the connection with
    // H3_NO_ERROR. Keep a clone inside the driver task so the connection stays
    // open for TCP and UDP streams opened after authentication.
    let keep_alive = sender.clone();
    let driver = tokio::spawn(async move {
        let mut driver = driver;
        let _keep_alive = keep_alive;
        // `wait_idle` resolves with the connection error once the peer closes.
        let _ = driver.wait_idle().await;
    });
    let padding = bytes_as_latin1(&random_padding(AUTH_PADDING_MIN, AUTH_PADDING_MAX));
    let request = auth_http_request(password, &padding)?;
    let mut stream = timeout("http3 send auth", sender.send_request(request))
        .await?
        .map_err(h3_err)?;
    timeout("http3 finish auth", stream.finish())
        .await?
        .map_err(h3_err)?;
    let response = match timeout("http3 recv auth", stream.recv_response()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            driver.abort();
            return Err(h3_err(error));
        }
        Err(error) => {
            driver.abort();
            return Err(error);
        }
    };
    // Drain any response body so the server can finish the stream. Auth itself
    // carries no body; a masquerade page may.
    loop {
        match timeout("http3 recv auth body", stream.recv_data()).await {
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => break,
            Ok(Err(error)) => {
                driver.abort();
                return Err(h3_err(error));
            }
            Err(error) => {
                driver.abort();
                return Err(error);
            }
        }
    }
    let fields = response_fields(&response);
    match auth_response_from_fields(&fields) {
        Ok(response) => Ok((response, driver)),
        Err(error) => {
            connection.close(VarInt::from_u32(CLOSE_PROTOCOL_ERROR as u32), b"auth");
            driver.abort();
            Err(error)
        }
    }
}

async fn timeout<T>(step: &'static str, fut: impl std::future::Future<Output = T>) -> Hy2Result<T> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, fut).await {
        Ok(value) => Ok(value),
        Err(_) => Err(Hy2Error::Timeout(step.into())),
    }
}

fn auth_http_request(password: &str, padding: &str) -> Hy2Result<Request<()>> {
    let mut headers = HeaderMap::new();
    headers.insert(header_name(HEADER_AUTH)?, header_value(password)?);
    headers.insert(header_name(HEADER_CC_RX)?, HeaderValue::from_static("0"));
    headers.insert(header_name(HEADER_PADDING)?, header_value(padding)?);
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(auth_uri()?)
        .body(())
        .map_err(|error| Hy2Error::Protocol(error.to_string()))?;
    *request.headers_mut() = headers;
    Ok(request)
}

fn auth_uri() -> Hy2Result<Uri> {
    Uri::builder()
        .scheme("https")
        .authority(URL_HOST)
        .path_and_query(URL_PATH)
        .build()
        .map_err(|error| Hy2Error::Protocol(error.to_string()))
}

fn header_name(name: &str) -> Hy2Result<HeaderName> {
    HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| Hy2Error::Protocol(format!("invalid header name {name}")))
}

fn header_value(value: &str) -> Hy2Result<HeaderValue> {
    HeaderValue::from_str(value).map_err(|_| Hy2Error::Protocol("header value is not ASCII".into()))
}

/// h3 keeps `:method`, `:scheme`, `:authority` and `:path` in the request line
/// rather than the header map, so they must be rebuilt for the field parser.
fn request_fields(request: &Request<()>) -> Vec<(String, String)> {
    let uri = request.uri();
    let mut fields = vec![
        (":method".to_owned(), request.method().as_str().to_owned()),
        (
            ":scheme".to_owned(),
            uri.scheme_str().unwrap_or_default().to_owned(),
        ),
        (
            ":authority".to_owned(),
            uri.authority()
                .map(|a| a.as_str().to_owned())
                .unwrap_or_default(),
        ),
        (
            ":path".to_owned(),
            uri.path_and_query()
                .map(|p| p.as_str().to_owned())
                .unwrap_or_else(|| "/".to_owned()),
        ),
    ];
    fields.extend(header_fields(request.headers()));
    fields
}

/// h3 keeps `:status` in the response line, so it is added as a pseudo-header
/// before the field parser checks the authentication status.
fn response_fields(response: &Response<()>) -> Vec<(String, String)> {
    let mut fields = vec![(":status".to_owned(), response.status().as_str().to_owned())];
    fields.extend(header_fields(response.headers()));
    fields
}

fn header_fields(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect()
}

fn h3_err(error: impl std::fmt::Display) -> Hy2Error {
    Hy2Error::Protocol(format!("http3: {error}"))
}

async fn drive_client_udp(
    inner: Arc<ClientInner>,
    mut outbound: mpsc::Receiver<UdpDatagram>,
) -> Hy2Result<()> {
    let mut packet_ids = HashMap::<u32, u16>::new();
    loop {
        tokio::select! {
            incoming = inner.connection.read_datagram() => {
                let bytes = match incoming {
                    Ok(bytes) => bytes,
                    Err(_) => return Err(Hy2Error::Closed),
                };
                let Ok(message) = decode_udp_message(&bytes) else { continue };
                let tx = inner.sessions.lock().expect("sessions").get(&message.session_id).cloned();
                let Some(tx) = tx else { continue };
                let mut map = inner.defraggers.lock().expect("defraggers");
                let defragger = map.entry(message.session_id).or_default();
                if let Ok(Some(datagram)) = defragger.feed(message) {
                    let _ = tx.try_send(datagram);
                }
            }
            outgoing = outbound.recv() => {
                let Some(datagram) = outgoing else { return Ok(()) };
                send_datagram(&inner.connection, &mut packet_ids, datagram).await?;
            }
        }
    }
}

async fn drive_server(
    inner: Arc<ServerInner>,
    mut udp_out: mpsc::Receiver<UdpDatagram>,
) -> Hy2Result<()> {
    let quic = h3_quinn::Connection::new(inner.connection.clone());
    let mut http = timeout("http3 server setup", h3::server::Connection::new(quic))
        .await?
        .map_err(h3_err)?;
    let mut packet_ids = HashMap::<u32, u16>::new();
    let mut authenticated = false;
    loop {
        tokio::select! {
            accepted = http.accept(), if !authenticated => {
                let resolver = match accepted {
                    Ok(Some(resolver)) => resolver,
                    Ok(None) => return Err(Hy2Error::Closed),
                    Err(error) => return Err(h3_err(error)),
                };
                let (request, mut stream) =
                    timeout("http3 resolve auth", resolver.resolve_request())
                        .await?
                        .map_err(h3_err)?;
                match answer_auth(&inner.password, &request, &mut stream).await {
                    Ok(()) => {
                        authenticated = true;
                        // The client opens proxy streams only after this
                        // response. Hold them out of HTTP/3 so accept_bi below
                        // reads the raw 0x401 request.
                        http.inner.conn.stop_accepting_bidi();
                    }
                    Err(Hy2Error::Auth) => {
                        // The 404 is already finished on its stream. Closing the
                        // QUIC connection now would discard it, so wait for the
                        // client to read the 404 and close. Bounded so a silent
                        // client cannot hold this task open.
                        let _ = timeout(
                            "client close after auth rejection",
                            inner.connection.closed(),
                        )
                        .await;
                        return Err(Hy2Error::Auth);
                    }
                    Err(error) => return Err(error),
                }
            }
            accepted = inner.connection.accept_bi(), if authenticated => {
                let (send, recv) = accepted.map_err(|_| Hy2Error::Closed)?;
                let shared = Arc::clone(&inner);
                tokio::spawn(async move {
                    if let Err(error) = serve_tcp(shared, send, recv).await {
                        tracing::debug!(%error, "hysteria2 tcp stream ended");
                    }
                });
            }
            incoming = inner.connection.read_datagram(), if authenticated => {
                let bytes = match incoming {
                    Ok(bytes) => bytes,
                    Err(_) => return Err(Hy2Error::Closed),
                };
                if let Ok(message) = decode_udp_message(&bytes) {
                    let _ = dispatch_udp(&inner, message).await;
                }
            }
            outgoing = udp_out.recv() => {
                let Some(datagram) = outgoing else { return Ok(()) };
                send_datagram(&inner.connection, &mut packet_ids, datagram).await?;
            }
        }
    }
}

async fn answer_auth<T>(
    password: &str,
    request: &Request<()>,
    stream: &mut h3::server::RequestStream<T, Bytes>,
) -> Hy2Result<()>
where
    T: h3::quic::BidiStream<Bytes> + Send,
{
    while timeout("http3 auth request body", stream.recv_data())
        .await?
        .map_err(h3_err)?
        .is_some()
    {}
    let fields = request_fields(request);
    let parsed = auth_request_from_fields(&fields);
    let accepted = parsed
        .as_ref()
        .is_ok_and(|parsed| passwords_equal(&parsed.auth, password));
    if !accepted {
        // PROTOCOL.md: a failed authentication looks like a web server that does
        // not understand the request. Status 233 is never sent.
        let response = Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(())
            .map_err(|error| Hy2Error::Protocol(error.to_string()))?;
        let _ = timeout("http3 auth rejection", stream.send_response(response)).await;
        let _ = timeout("http3 auth rejection finish", stream.finish()).await;
        return Err(Hy2Error::Auth);
    }
    let padding = bytes_as_latin1(&random_padding(AUTH_PADDING_MIN, AUTH_PADDING_MAX));
    let mut headers = HeaderMap::new();
    headers.insert(header_name(HEADER_UDP)?, HeaderValue::from_static("true"));
    headers.insert(header_name(HEADER_CC_RX)?, HeaderValue::from_static("0"));
    headers.insert(header_name(HEADER_PADDING)?, header_value(&padding)?);
    let mut response = Response::builder()
        .status(STATUS_AUTH_OK)
        .body(())
        .map_err(|error| Hy2Error::Protocol(error.to_string()))?;
    *response.headers_mut() = headers;
    timeout("http3 auth response", stream.send_response(response))
        .await?
        .map_err(h3_err)?;
    timeout("http3 auth response finish", stream.finish())
        .await?
        .map_err(h3_err)?;
    Ok(())
}

async fn serve_tcp(
    inner: Arc<ServerInner>,
    send: SendStream,
    mut recv: RecvStream,
) -> Hy2Result<()> {
    let (kind, payload) = read_msg(&mut recv, MAX_ADDRESS_LENGTH + MAX_PADDING_LENGTH + 32).await?;
    if kind != MSG_TCP_REQUEST {
        return Err(Hy2Error::Protocol("expected tcp request".into()));
    }
    let request = decode_tcp_request(&payload)?;
    let (host, port) = split_host_port(&request.address)?;
    let stream = ServerTcp {
        send,
        recv,
        pending: Vec::new(),
        responded: false,
    };
    inner
        .accept_tx
        .send(Accepted::Tcp { host, port, stream })
        .await
        .map_err(|_| Hy2Error::Closed)
}

async fn dispatch_udp(inner: &ServerInner, message: UdpMessage) -> Hy2Result<()> {
    let (host, port) = split_host_port(&message.address)?;
    let session_id = message.session_id;
    let mut created = None;
    let datagram = {
        let mut sessions = inner.udp_sessions.lock().expect("server udp sessions");
        if !sessions.contains_key(&session_id) && sessions.len() >= MAX_UDP_SESSIONS {
            return Err(Hy2Error::Limit("too many udp sessions".into()));
        }
        let session = sessions.entry(session_id).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(64);
            created = Some((tx.clone(), rx));
            UdpSession {
                host: host.clone(),
                port,
                tx,
                defragger: Defragger::new(),
            }
        });
        if session.host != host || session.port != port {
            return Err(Hy2Error::Protocol("udp session address changed".into()));
        }
        session.defragger.feed(message)?
    };
    if let Some((_tx, rx)) = created {
        let association = ServerUdp {
            session_id,
            host,
            port,
            outbound: inner.udp_out.clone(),
            inbound: AsyncMutex::new(rx),
            pending: Arc::clone(&inner.udp_pending),
        };
        if let Some(datagram) = datagram {
            inner
                .udp_pending
                .lock()
                .expect("udp pending")
                .entry(session_id)
                .or_default()
                .push(datagram);
        }
        if inner
            .accept_tx
            .send(Accepted::Udp { association })
            .await
            .is_err()
        {
            return Err(Hy2Error::Closed);
        }
    } else if let Some(datagram) = datagram {
        let tx = inner
            .udp_sessions
            .lock()
            .expect("server udp sessions")
            .get(&session_id)
            .map(|session| session.tx.clone());
        if let Some(tx) = tx {
            let _ = tx.try_send(datagram);
        }
    }
    Ok(())
}

async fn send_datagram(
    connection: &Connection,
    packet_ids: &mut HashMap<u32, u16>,
    datagram: UdpDatagram,
) -> Hy2Result<()> {
    let max_size = connection
        .max_datagram_size()
        .unwrap_or(MAX_DATAGRAM_FRAME_SIZE);
    let max_size = max_size.clamp(1, MAX_DATAGRAM_FRAME_SIZE);
    let mut message = UdpMessage {
        session_id: datagram.session_id,
        packet_id: 0,
        frag_id: 0,
        frag_count: 1,
        address: datagram.address,
        data: datagram.data,
    };
    let encoded = encode_udp_message(&message)?;
    if encoded.len() <= max_size {
        return send_one(connection, encoded).await;
    }
    let next = packet_ids.entry(datagram.session_id).or_insert(0);
    *next = next.wrapping_add(1);
    if *next == 0 {
        *next = 1;
    }
    message.packet_id = *next;
    let fragments = fragment_udp_message(&message, max_size)
        .ok_or_else(|| Hy2Error::Limit("udp datagram cannot be fragmented".into()))?;
    for fragment in fragments {
        send_one(connection, encode_udp_message(&fragment)?).await?;
    }
    Ok(())
}

async fn send_one(connection: &Connection, bytes: Vec<u8>) -> Hy2Result<()> {
    match connection.send_datagram(bytes.into()) {
        Ok(()) => Ok(()),
        Err(SendDatagramError::TooLarge) => {
            Err(Hy2Error::Limit("datagram exceeds peer maximum".into()))
        }
        Err(SendDatagramError::UnsupportedByPeer | SendDatagramError::Disabled) => {
            Err(Hy2Error::UdpDisabled)
        }
        Err(SendDatagramError::ConnectionLost(_)) => Err(Hy2Error::Closed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(address: &str, padding: &[u8]) -> TcpRequest {
        TcpRequest {
            address: address.into(),
            padding: padding.to_vec(),
        }
    }

    #[test]
    fn tcp_request_round_trip_uses_official_varint_layout() {
        let frame = encode_tcp_request(&request("example.com:443", b"abcd")).unwrap();
        assert_eq!(&frame[..2], &[0x44, 0x01], "0x401 is a two-byte varint");
        let decoded = decode_tcp_request(&frame).unwrap();
        assert_eq!(decoded.address, "example.com:443");
        assert_eq!(decoded.padding, b"abcd");
    }

    #[test]
    fn tcp_request_rejects_truncation_bad_type_and_overlong_padding() {
        let frame = encode_tcp_request(&request("a:1", b"zz")).unwrap();
        assert!(decode_tcp_request(&frame[..frame.len() - 1]).is_err());
        assert!(decode_tcp_request(&[0x00]).is_err());
        let huge = request("a:1", &vec![b'x'; MAX_PADDING_LENGTH + 1]);
        assert!(encode_tcp_request(&huge).is_err());
        let mut almost = encode_tcp_request(&request("a:1", &[])).unwrap();
        almost.pop();
        assert!(decode_tcp_request(&almost).is_err());
    }

    #[test]
    fn tcp_response_status_and_padding_round_trip() {
        let ok = TcpResponse {
            ok: true,
            message: "Connected".into(),
            padding: b"pad".to_vec(),
        };
        assert_eq!(
            decode_tcp_response(&encode_tcp_response(&ok).unwrap()).unwrap(),
            ok
        );
        let err = TcpResponse {
            ok: false,
            message: "refused".into(),
            padding: Vec::new(),
        };
        let wire = encode_tcp_response(&err).unwrap();
        assert_eq!(wire[0], TCP_STATUS_ERROR);
        assert_eq!(decode_tcp_response(&wire).unwrap(), err);
        assert!(decode_tcp_response(&[0x02, 0x00, 0x00]).is_err());
        assert!(decode_tcp_response(&wire[..2]).is_err());
    }

    #[test]
    fn udp_message_round_trip_and_fragment_reassembly() {
        let whole = UdpMessage {
            session_id: 7,
            packet_id: 0,
            frag_id: 0,
            frag_count: 1,
            address: "8.8.8.8:53".into(),
            data: b"dns".to_vec(),
        };
        let wire = encode_udp_message(&whole).unwrap();
        assert_eq!(&wire[..4], &7u32.to_be_bytes());
        assert_eq!(decode_udp_message(&wire).unwrap(), whole);
        assert!(decode_udp_message(&wire[..8]).is_err());
        assert!(decode_udp_message(&[]).is_err());

        let payload = b"abcdefghijklmnopqrstuvwxyz".to_vec();
        let message = UdpMessage {
            session_id: 3,
            packet_id: 9,
            frag_id: 0,
            frag_count: 1,
            address: "example:9".into(),
            data: payload.clone(),
        };
        let header = message.header_size();
        let parts = fragment_udp_message(&message, header + 4).unwrap();
        assert!(parts.len() > 1);
        assert!(parts.len() <= MAX_UDP_FRAGMENTS);
        assert!(parts
            .iter()
            .all(|part| encode_udp_message(part).unwrap().len() <= header + 4));
        let mut defragger = Defragger::new();
        let mut complete = None;
        for part in parts.iter().rev() {
            complete = defragger.feed(part.clone()).unwrap();
        }
        let complete = complete.expect("all fragments");
        assert_eq!(complete.data, payload);
        assert_eq!(complete.address, "example:9");
        assert!(fragment_udp_message(&message, header).is_none());
    }

    #[test]
    fn defragger_drops_previous_packet_when_id_changes() {
        let first = UdpMessage {
            session_id: 1,
            packet_id: 4,
            frag_id: 0,
            frag_count: 2,
            address: "h:1".into(),
            data: b"aa".to_vec(),
        };
        let mut other = first.clone();
        other.packet_id = 5;
        other.frag_id = 0;
        other.data = b"bb".to_vec();
        let mut done = other.clone();
        done.frag_id = 1;
        done.data = b"cc".to_vec();
        let mut defragger = Defragger::new();
        assert!(defragger.feed(first).unwrap().is_none());
        assert!(defragger.feed(other).unwrap().is_none());
        let merged = defragger.feed(done).unwrap().unwrap();
        assert_eq!(merged.data, b"bbcc");
    }

    #[test]
    fn password_compare_is_exact_and_checks_full_length() {
        assert!(passwords_equal("secret", "secret"));
        assert!(!passwords_equal("secret", "secreT"));
        assert!(!passwords_equal("secret", "secret2"));
        assert!(!passwords_equal("secret", ""));
        assert!(passwords_equal("", ""));
    }

    #[test]
    fn auth_headers_round_trip_status_233() {
        let request = AuthRequest {
            auth: "pw".to_owned(),
            rx: 0,
            padding: b"pad".to_vec(),
        };
        let fields = decode_field_section(&encode_auth_request_headers(&request)).unwrap();
        let decoded = auth_request_from_fields(&fields).unwrap();
        assert_eq!(decoded.auth, "pw");
        assert_eq!(decoded.rx, 0);
        assert_eq!(decoded.padding, b"pad");

        let response = AuthResponse {
            udp_enabled: true,
            rx: 0,
            rx_auto: false,
            padding: b"ok".to_vec(),
        };
        let fields = decode_field_section(&encode_auth_response_headers(&response)).unwrap();
        assert!(auth_response_from_fields(&fields).unwrap().udp_enabled);
        let wrong = AuthResponse {
            udp_enabled: false,
            rx: 0,
            rx_auto: true,
            padding: Vec::new(),
        };
        let fields = decode_field_section(&encode_auth_response_headers(&wrong)).unwrap();
        let decoded = auth_response_from_fields(&fields).unwrap();
        assert!(decoded.rx_auto);
        assert!(!decoded.udp_enabled);
    }

    #[tokio::test]
    async fn local_certificate_loopback_forwards_tcp_and_udp() {
        let cert = rcgen::generate_simple_self_signed(vec!["hy2.test".into()]).unwrap();
        let cert_pem = cert.cert.pem();
        let key_pem = cert.key_pair.serialize_pem();
        let root = CertificateDer::from(cert.cert.der().to_vec());
        let server = bind_server(
            "127.0.0.1:0".parse().unwrap(),
            cert_pem.as_bytes(),
            key_pem.as_bytes(),
            "s3cret",
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let connection = server.accept().await.unwrap();
            let accepted = connection.accept().await.unwrap();
            match accepted {
                Accepted::Tcp {
                    host,
                    port,
                    mut stream,
                } => {
                    assert_eq!((host.as_str(), port), ("example.com", 443));
                    // The client waits for this response inside `open_tcp`
                    // before it writes any payload, so respond first.
                    stream.respond(true, "Connected").await.unwrap();
                    let mut buf = [0u8; 4];
                    stream.read(&mut buf).await.unwrap();
                    assert_eq!(&buf, b"ping");
                    stream.write_all(b"pong").await.unwrap();
                }
                Accepted::Udp { .. } => panic!("expected tcp first"),
            }
            let accepted = connection.accept().await.unwrap();
            match accepted {
                Accepted::Udp { association } => {
                    assert_eq!(association.host(), "1.2.3.4");
                    assert_eq!(association.port(), 53);
                    let packet = association.recv().await.unwrap();
                    assert_eq!(packet.data, b"query");
                    association.send(b"answer").await.unwrap();
                }
                Accepted::Tcp { .. } => panic!("expected udp"),
            }
            connection
        });
        let client = connect_client(address, "hy2.test", "s3cret", Some(root))
            .await
            .unwrap();
        let mut tcp = client.open_tcp("example.com", 443).await.unwrap();
        tcp.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        tcp.read(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
        let udp = client.open_udp().await.unwrap();
        udp.send_to("1.2.3.4", 53, b"query").await.unwrap();
        let reply = udp.recv().await.unwrap();
        assert_eq!(reply.data, b"answer");
        client.close();
        let held = server_task.await.unwrap();
        held.close();
    }

    #[tokio::test]
    async fn wrong_password_and_wrong_server_name_fail() {
        let cert = rcgen::generate_simple_self_signed(vec!["hy2.test".into()]).unwrap();
        let cert_pem = cert.cert.pem();
        let key_pem = cert.key_pair.serialize_pem();
        let root = CertificateDer::from(cert.cert.der().to_vec());
        let server = bind_server(
            "127.0.0.1:0".parse().unwrap(),
            cert_pem.as_bytes(),
            key_pem.as_bytes(),
            "s3cret",
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let accept_task = tokio::spawn(async move {
            let mut shutdown_rx = shutdown_rx;
            loop {
                tokio::select! {
                    incoming = server.accept() => {
                        let Ok(connection) = incoming else { break };
                        tokio::spawn(async move {
                            let _ = connection.accept().await;
                        });
                    }
                    _ = &mut shutdown_rx => break,
                }
            }
            server.close();
        });
        let bad_password = connect_client(address, "hy2.test", "nope", Some(root.clone())).await;
        match bad_password {
            Err(Hy2Error::Auth) => {}
            Err(error) => panic!("wrong password must fail authentication, got {error:?}"),
            Ok(_) => panic!("wrong password must fail authentication, but it succeeded"),
        }
        let bad_name = connect_client(address, "other.test", "s3cret", Some(root)).await;
        assert!(matches!(bad_name, Err(Hy2Error::Tls(_))));
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, accept_task).await;
    }
}
