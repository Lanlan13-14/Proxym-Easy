//! Shadowsocks AEAD codecs: SIP004 (2017) and SIP022 (2022).
//!
//! Runtime-callable types are [`Method`], [`TcpClientCodec`], [`TcpServerCodec`],
//! and [`UdpCipher`]. The older `Ss2022*` / `Ss2017*` types remain and share the
//! same primitives, so existing SIP022 TCP tests keep their wire behavior.
//!
//! This module does not do socket I/O, random salt generation, or the mandatory
//! 60-second incoming-salt replay cache. Callers supply salts and timestamps and
//! must reject replayed salts before accepting a request. Opening headers must be
//! written in one shot; trailing bytes after an opening header are retained for
//! ordinary chunk decoding.
//!
//! # SS2022 TCP (SIP022 §3.1)
//!
//! Session subkey is BLAKE3 keyed derivation (`blake3::Hasher::new_derive_key`)
//! over `psk || salt` with context `"shadowsocks 2022 session subkey"`. Output
//! length follows the method (16 or 32). Nonce is a 12-byte little-endian counter
//! starting at zero; every AEAD call consumes one nonce.
//!
//! Request: salt || AEAD(type=0 || timestamp || variable_len) || AEAD(address ||
//! padding_len || padding || initial payload) || chunks.
//! Response: salt || AEAD(type=1 || timestamp || request_salt || payload_len) ||
//! AEAD(initial payload) || chunks.
//! Ordinary chunk: AEAD(u16be length) || AEAD(payload). Payload max is 0xFFFF.
//!
//! # SS2017 TCP (SIP004)
//!
//! Master key is the raw key, or `EVP_BytesToKey(MD5, password, key_len, salt=empty)`.
//! Session subkey is HKDF-SHA1(salt, key, info=`ss-subkey`). Salt length equals the
//! key length. Stream is salt || repeated AEAD(u16be length) || AEAD(payload).
//! Length is capped at 0x3FFF. The first plaintext is SOCKS address || payload.
//! There is no SIP022 timestamp or typed header.
//!
//! # SS2017 UDP (SIP004)
//!
//! Each packet is independent: `salt || AEAD(address || payload) || tag`, nonce all
//! zeros, subkey HKDF-SHA1 as above.
//!
//! # SS2022 UDP (SIP022 §3.2 / §4.1) — official layout, not the TCP header
//!
//! AES-GCM (`2022-blake3-aes-128-gcm`, `2022-blake3-aes-256-gcm`):
//!
//! ```text
//! request/response packet:
//! +---------------------------+---------------------------+
//! | AES-ECB(PSK, separate hdr)| AEAD body                 |
//! +---------------------------+---------------------------+
//! | 16 bytes                  | variable + 16-byte tag    |
//! +---------------------------+---------------------------+
//!
//! separate header (plaintext, one AES block):
//! +------------------+------------------+
//! | session id       | packet id        |
//! +------------------+------------------+
//! | 8 bytes          | u64be            |
//! +------------------+------------------+
//!
//! AEAD nonce = separate_header[4..16] (12 bytes: session id[4..8] || packet id).
//! AEAD key  = BLAKE3 derive-key XOF("shadowsocks 2022 session subkey",
//!             psk || session_id as 8 big-endian bytes) truncated to the method
//!             key length. shadowsocks-crypto 0.8 `UdpCipher` writes that id with
//!             `put_u64`, not as an opaque TCP-style salt.
//! The salt of a TCP stream is not used. Client and server use independent
//! random session ids. Packet id starts at 0 and increments per direction.
//! A server cipher may be created before the client id is known. The first
//! authenticated client request binds that id in place; later requests must
//! match it, and responses echo it. The server packet-id counter is not reset.
//!
//! Client body plaintext:
//!   type=0 || timestamp u64be || padding_len u16be || padding || address || payload
//! Server body plaintext:
//!   type=1 || timestamp u64be || client_session_id(8) || padding_len u16be
//!   || padding || address || payload
//!
//! ChaCha (`2022-blake3-chacha20-poly1305`), SIP022 §4.1:
//!
//! ```text
//! +----------------------+---------------------------+
//! | random nonce         | XChaCha20-Poly1305 body   |
//! +----------------------+---------------------------+
//! | 24 bytes             | variable + 16-byte tag    |
//! +----------------------+---------------------------+
//! ```
//!
//! Key is the 32-byte PSK directly (no session subkey). Session id and packet id
//! move into the body. Client body: session_id(8) || packet_id u64be || type=0 ||
//! timestamp || padding_len || padding || address || payload. Server body adds
//! client_session_id (8 bytes) after the timestamp.
//!
//! Identity headers (EIH) are not implemented.

use std::net::{Ipv4Addr, Ipv6Addr};

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit as AesKeyInit};
use aes::{Aes128, Aes256};
use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes128Gcm, Aes256Gcm};
use base64::Engine as _;
use chacha20poly1305::{ChaCha20Poly1305, XChaCha20Poly1305};

const SESSION_SUBKEY_CONTEXT: &str = "shadowsocks 2022 session subkey";
const SS2017_SUBKEY_INFO: &[u8] = b"ss-subkey";
const NONCE_LEN: usize = 12;
const XNONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const LENGTH_FIELD_LEN: usize = 2;
/// Largest ordinary payload in one SIP022 chunk (`MAX_PACKET_SIZE`).
const MAX_CHUNK_PAYLOAD: usize = 0xFFFF;
/// SIP004 payload cap. The top two bits of the length are reserved and must be zero.
const SS2017_MAX_CHUNK_PAYLOAD: usize = 0x3FFF;
/// Maximum allowed difference between a header timestamp and the local clock.
pub const MAX_TIMESTAMP_SKEW_SECS: u64 = 30;
/// Maximum request-header / UDP padding size permitted by SIP022.
pub const MAX_PADDING_LEN: usize = 900;

const HEADER_TYPE_CLIENT_STREAM: u8 = 0;
const HEADER_TYPE_SERVER_STREAM: u8 = 1;
const HEADER_TYPE_CLIENT_PACKET: u8 = 0;
const HEADER_TYPE_SERVER_PACKET: u8 = 1;

// ---------------------------------------------------------------------------
// Methods
// ---------------------------------------------------------------------------

/// Cipher method parsed from a configuration string.
///
/// 2017 names are SIP004 (`aes-128-gcm`, `aes-256-gcm`, `chacha20-ietf-poly1305`).
/// 2022 names are SIP022 (`2022-blake3-aes-128-gcm`, `2022-blake3-aes-256-gcm`,
/// `2022-blake3-chacha20-poly1305`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// SIP004 `aes-128-gcm`. Key and salt are 16 bytes.
    Aes128Gcm2017,
    /// SIP004 `aes-256-gcm`. Key and salt are 32 bytes.
    Aes256Gcm2017,
    /// SIP004 `chacha20-ietf-poly1305`. Key and salt are 32 bytes.
    Chacha20Poly1305_2017,
    /// SIP022 `2022-blake3-aes-128-gcm`. PSK and salt are 16 bytes.
    Aes128Gcm2022,
    /// SIP022 `2022-blake3-aes-256-gcm`. PSK and salt are 32 bytes.
    Aes256Gcm2022,
    /// SIP022 `2022-blake3-chacha20-poly1305`. PSK and salt are 32 bytes.
    Chacha20Poly1305_2022,
}

impl Method {
    /// Parses a method name. Comparison is case-sensitive, matching the specs.
    pub fn parse(name: &str) -> Result<Self, String> {
        match name {
            "aes-128-gcm" => Ok(Self::Aes128Gcm2017),
            "aes-256-gcm" => Ok(Self::Aes256Gcm2017),
            "chacha20-ietf-poly1305" => Ok(Self::Chacha20Poly1305_2017),
            "2022-blake3-aes-128-gcm" => Ok(Self::Aes128Gcm2022),
            "2022-blake3-aes-256-gcm" => Ok(Self::Aes256Gcm2022),
            "2022-blake3-chacha20-poly1305" => Ok(Self::Chacha20Poly1305_2022),
            other => Err(format!("unsupported shadowsocks method {other}")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aes128Gcm2017 => "aes-128-gcm",
            Self::Aes256Gcm2017 => "aes-256-gcm",
            Self::Chacha20Poly1305_2017 => "chacha20-ietf-poly1305",
            Self::Aes128Gcm2022 => "2022-blake3-aes-128-gcm",
            Self::Aes256Gcm2022 => "2022-blake3-aes-256-gcm",
            Self::Chacha20Poly1305_2022 => "2022-blake3-chacha20-poly1305",
        }
    }

    pub fn is_2022(self) -> bool {
        matches!(
            self,
            Self::Aes128Gcm2022 | Self::Aes256Gcm2022 | Self::Chacha20Poly1305_2022
        )
    }

    /// PSK / master-key length, which is also the TCP salt length.
    pub fn key_len(self) -> usize {
        match self {
            Self::Aes128Gcm2017 | Self::Aes128Gcm2022 => 16,
            Self::Aes256Gcm2017
            | Self::Chacha20Poly1305_2017
            | Self::Aes256Gcm2022
            | Self::Chacha20Poly1305_2022 => 32,
        }
    }

    pub fn salt_len(self) -> usize {
        self.key_len()
    }

    fn edition(self) -> Edition {
        if self.is_2022() {
            Edition::Sip022
        } else {
            Edition::Sip004
        }
    }

    fn aead_kind(self) -> AeadKind {
        match self {
            Self::Aes128Gcm2017 | Self::Aes128Gcm2022 => AeadKind::Aes128Gcm,
            Self::Aes256Gcm2017 | Self::Aes256Gcm2022 => AeadKind::Aes256Gcm,
            Self::Chacha20Poly1305_2017 | Self::Chacha20Poly1305_2022 => AeadKind::ChaCha20Poly1305,
        }
    }
}

#[derive(Clone, Copy)]
enum Edition {
    Sip004,
    Sip022,
}

#[derive(Clone, Copy)]
enum AeadKind {
    Aes128Gcm,
    Aes256Gcm,
    ChaCha20Poly1305,
}

/// SIP022 cipher methods. `Aes128Gcm` is `2022-blake3-aes-128-gcm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ss2022Method {
    /// `2022-blake3-aes-128-gcm` (16-byte PSK and salt).
    Aes128Gcm,
    /// `2022-blake3-aes-256-gcm` (32-byte PSK and salt).
    Aes256Gcm,
    /// `2022-blake3-chacha20-poly1305` (32-byte PSK and salt).
    Chacha20Poly1305,
}

impl Ss2022Method {
    fn method(self) -> Method {
        match self {
            Self::Aes128Gcm => Method::Aes128Gcm2022,
            Self::Aes256Gcm => Method::Aes256Gcm2022,
            Self::Chacha20Poly1305 => Method::Chacha20Poly1305_2022,
        }
    }
}

/// PSK / salt length in bytes for a SIP022 method.
pub fn key_len(method: Ss2022Method) -> usize {
    method.method().key_len()
}

/// Decodes a base64 PSK and checks that its length matches the method.
pub fn parse_psk(method: Ss2022Method, base64_psk: &str) -> Result<Vec<u8>, String> {
    let psk = base64::engine::general_purpose::STANDARD
        .decode(base64_psk)
        .map_err(|e| format!("invalid base64 PSK: {e}"))?;
    let expected = key_len(method);
    if psk.len() != expected {
        return Err(format!(
            "PSK must decode to {expected} bytes, got {}",
            psk.len()
        ));
    }
    Ok(psk)
}

/// Derives the per-session subkey from the PSK and the connection salt.
///
/// BLAKE3 keyed derivation with context `"shadowsocks 2022 session subkey"` over
/// `psk || salt`. The output length is `psk.len()` (16 for AES-128-GCM, 32 otherwise),
/// taken from the XOF. `derive_key` itself always returns 32 bytes, so AES-128 cannot
/// use it directly.
pub fn session_key(psk: &[u8], salt: &[u8]) -> Vec<u8> {
    blake3_derive(psk.len(), psk, salt)
}

fn blake3_derive(out_len: usize, psk: &[u8], salt: &[u8]) -> Vec<u8> {
    blake3_derive_material(out_len, &[psk, salt])
}

/// UDP AES session subkey.
///
/// shadowsocks-crypto 0.8 `v2::udp::aes_gcm::Cipher::new` appends `session_id`
/// with `BytesMut::put_u64`, which is big-endian. Passing the raw `[u8; 8]`
/// matches that encoding. TCP must keep using [`blake3_derive`] with the salt
/// bytes unchanged.
fn blake3_udp_session_key(out_len: usize, psk: &[u8], session_id: &[u8; 8]) -> Vec<u8> {
    let encoded = u64::from_be_bytes(*session_id).to_be_bytes();
    blake3_derive_material(out_len, &[psk, &encoded])
}

fn blake3_derive_material(out_len: usize, parts: &[&[u8]]) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new_derive_key(SESSION_SUBKEY_CONTEXT);
    for part in parts {
        hasher.update(part);
    }
    let mut out = vec![0u8; out_len];
    hasher.finalize_xof().fill(&mut out);
    out
}

/// SIP004 methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ss2017Method {
    /// `aes-128-gcm` (16-byte key and salt).
    Aes128Gcm,
    /// `aes-256-gcm` (32-byte key and salt).
    Aes256Gcm,
    /// `chacha20-ietf-poly1305` (32-byte key and salt).
    Chacha20Poly1305,
}

impl Ss2017Method {
    fn method(self) -> Method {
        match self {
            Self::Aes128Gcm => Method::Aes128Gcm2017,
            Self::Aes256Gcm => Method::Aes256Gcm2017,
            Self::Chacha20Poly1305 => Method::Chacha20Poly1305_2017,
        }
    }
}

pub fn ss2017_key_len(method: Ss2017Method) -> usize {
    method.method().key_len()
}

/// HKDF-SHA1 session subkey. Output length equals the method key length.
pub fn ss2017_session_key(
    method: Ss2017Method,
    key: &[u8],
    salt: &[u8],
) -> Result<Vec<u8>, String> {
    let expected = ss2017_key_len(method);
    if key.len() != expected || salt.len() != expected {
        return Err("invalid SS2017 key or salt length".into());
    }
    hkdf_sha1(key, salt, SS2017_SUBKEY_INFO, expected)
}

fn hkdf_sha1(key: &[u8], salt: &[u8], info: &[u8], out_len: usize) -> Result<Vec<u8>, String> {
    let hk = hkdf::Hkdf::<sha1::Sha1>::new(Some(salt), key);
    let mut out = vec![0u8; out_len];
    hk.expand(info, &mut out)
        .map_err(|_| "HKDF-SHA1 expansion failed".to_string())?;
    Ok(out)
}

/// OpenSSL `EVP_BytesToKey` with MD5, one iteration, and an empty salt.
///
/// `D_0 = empty`, `D_i = MD5(D_{i-1} || password || salt)` until `key_len` bytes
/// are collected. Used only to turn a SIP004 password into a master key.
pub fn evp_bytes_to_key(password: &[u8], key_len: usize) -> Vec<u8> {
    evp_bytes_to_key_salt(password, key_len, b"")
}

fn evp_bytes_to_key_salt(password: &[u8], key_len: usize, salt: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key_len);
    let mut prev = [0u8; 16];
    let mut prev_len = 0usize;
    while out.len() < key_len {
        let mut md5 = Md5::new();
        if prev_len != 0 {
            md5.update(&prev);
        }
        md5.update(password);
        md5.update(salt);
        prev = md5.finalize();
        prev_len = 16;
        let need = (key_len - out.len()).min(16);
        out.extend_from_slice(&prev[..need]);
    }
    out
}

// ---------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------

/// Encodes a SOCKS-style target address: ATYP, address, then port (big-endian).
///
/// Returns an empty `Vec` when the host is invalid (empty, or a domain longer than 255
/// bytes). Use [`try_encode_target_address`] to get the error message.
pub fn encode_target_address(host: &str, port: u16) -> Vec<u8> {
    try_encode_target_address(host, port).unwrap_or_default()
}

/// Same as [`encode_target_address`], but reports why the host was rejected.
pub fn try_encode_target_address(host: &str, port: u16) -> Result<Vec<u8>, String> {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let mut out = Vec::with_capacity(host.len() + 4);
    if let Ok(v4) = bare.parse::<Ipv4Addr>() {
        out.push(0x01);
        out.extend_from_slice(&v4.octets());
    } else if let Ok(v6) = bare.parse::<Ipv6Addr>() {
        out.push(0x04);
        out.extend_from_slice(&v6.octets());
    } else {
        if host.starts_with('[') || host.ends_with(']') {
            return Err("malformed IPv6 literal".to_string());
        }
        let name = host.as_bytes();
        if name.is_empty() {
            return Err("target domain is empty".to_string());
        }
        let len = u8::try_from(name.len())
            .map_err(|_| "target domain is longer than 255 bytes".to_string())?;
        out.push(0x03);
        out.push(len);
        out.extend_from_slice(name);
    }
    out.extend_from_slice(&port.to_be_bytes());
    Ok(out)
}

/// Decoded SOCKS target used by TCP request headers and UDP packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ss2022TargetAddress {
    pub host: String,
    pub port: u16,
}

/// Alias used by the runtime codecs. Same layout as [`Ss2022TargetAddress`].
pub type TargetAddress = Ss2022TargetAddress;

/// SIP022 client request variable header and its initial payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ss2022ClientRequestHeader {
    pub timestamp_secs: u64,
    /// Request-stream salt, which a server must echo in its response fixed header.
    pub request_salt: Vec<u8>,
    pub target: Ss2022TargetAddress,
    pub padding: Vec<u8>,
    pub initial_payload: Vec<u8>,
}

/// SIP022 server response's first payload (the fixed header carries its length).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ss2022ServerResponseHeader {
    pub timestamp_secs: u64,
    pub request_salt: Vec<u8>,
    pub initial_payload: Vec<u8>,
}

fn decode_target_address(input: &[u8]) -> Result<(Ss2022TargetAddress, usize), String> {
    let atyp = *input
        .first()
        .ok_or_else(|| "missing target address type".to_string())?;
    let (host, address_len) = match atyp {
        0x01 => {
            if input.len() < 1 + 4 + 2 {
                return Err("truncated IPv4 target address".to_string());
            }
            let address = Ipv4Addr::new(input[1], input[2], input[3], input[4]);
            (address.to_string(), 1 + 4)
        }
        0x04 => {
            if input.len() < 1 + 16 + 2 {
                return Err("truncated IPv6 target address".to_string());
            }
            let octets: [u8; 16] = input[1..17]
                .try_into()
                .expect("checked IPv6 address length");
            (Ipv6Addr::from(octets).to_string(), 1 + 16)
        }
        0x03 => {
            if input.len() < 2 {
                return Err("truncated domain target address".to_string());
            }
            let name_len = usize::from(input[1]);
            if name_len == 0 {
                return Err("target domain is empty".to_string());
            }
            let end = 2 + name_len;
            if input.len() < end + 2 {
                return Err("truncated domain target address".to_string());
            }
            let name = std::str::from_utf8(&input[2..end])
                .map_err(|_| "target domain is not valid UTF-8".to_string())?;
            (name.to_string(), end)
        }
        other => return Err(format!("unsupported target address type {other:#x}")),
    };
    let port = u16::from_be_bytes([input[address_len], input[address_len + 1]]);
    Ok((Ss2022TargetAddress { host, port }, address_len + 2))
}

/// Returns true when a request timestamp is within [`MAX_TIMESTAMP_SKEW_SECS`] of now.
pub fn timestamp_ok(unix_secs: u64, now_secs: u64) -> bool {
    unix_secs.abs_diff(now_secs) <= MAX_TIMESTAMP_SKEW_SECS
}

fn check_key_and_salt(method: Method, key: &[u8], salt: &[u8]) -> Result<(), String> {
    let expected = method.key_len();
    if key.len() != expected {
        return Err(format!("key must be {expected} bytes, got {}", key.len()));
    }
    if salt.len() != expected {
        return Err(format!("salt must be {expected} bytes, got {}", salt.len()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// AEAD
// ---------------------------------------------------------------------------

/// Little-endian counter used as the AEAD nonce. `width` is 12 (GCM/ChaCha) or 24.
struct NonceCounter {
    value: [u8; XNONCE_LEN],
    width: usize,
    exhausted: bool,
}

impl NonceCounter {
    fn new(width: usize) -> Self {
        Self {
            value: [0; XNONCE_LEN],
            width,
            exhausted: false,
        }
    }

    /// Returns the current nonce and advances the counter.
    fn take_nonce(&mut self) -> Result<[u8; XNONCE_LEN], String> {
        if self.exhausted {
            return Err("nonce counter exhausted".to_string());
        }
        let current = self.value;
        let mut wrapped_all = true;
        for byte in &mut self.value[..self.width] {
            let (sum, overflow) = byte.overflowing_add(1);
            *byte = sum;
            if !overflow {
                wrapped_all = false;
                break;
            }
        }
        if wrapped_all {
            self.exhausted = true;
        }
        Ok(current)
    }
}

/// AEAD selected by method. The key is owned once and reused for every chunk.
enum AeadCipher {
    Aes128Gcm(Box<Aes128Gcm>),
    Aes256Gcm(Box<Aes256Gcm>),
    ChaCha20Poly1305(ChaCha20Poly1305),
}

impl AeadCipher {
    fn new(kind: AeadKind, session_key: &[u8]) -> Result<Self, String> {
        match kind {
            AeadKind::Aes128Gcm => Aes128Gcm::new_from_slice(session_key)
                .map(|c| Self::Aes128Gcm(Box::new(c)))
                .map_err(|_| "invalid AES-128-GCM key length".to_string()),
            AeadKind::Aes256Gcm => Aes256Gcm::new_from_slice(session_key)
                .map(|c| Self::Aes256Gcm(Box::new(c)))
                .map_err(|_| "invalid AES-256-GCM key length".to_string()),
            AeadKind::ChaCha20Poly1305 => ChaCha20Poly1305::new_from_slice(session_key)
                .map(Self::ChaCha20Poly1305)
                .map_err(|_| "invalid ChaCha20-Poly1305 key length".to_string()),
        }
    }

    /// Encrypts `plain` in place (the buffer grows by the 16-byte tag).
    fn seal_in_place(&self, nonce: &[u8], buf: &mut Vec<u8>) -> Result<(), String> {
        let n = GenericArray::from_slice(&nonce[..NONCE_LEN]);
        let result = match self {
            Self::Aes128Gcm(c) => c.encrypt_in_place(n, b"", buf),
            Self::Aes256Gcm(c) => c.encrypt_in_place(n, b"", buf),
            Self::ChaCha20Poly1305(c) => c.encrypt_in_place(n, b"", buf),
        };
        result.map_err(|_| "AEAD seal failed".to_string())
    }

    /// Decrypts `buf` in place (the buffer shrinks by the tag) .
    fn open_in_place(&self, nonce: &[u8], buf: &mut Vec<u8>) -> Result<(), String> {
        let n = GenericArray::from_slice(&nonce[..NONCE_LEN]);
        let result = match self {
            Self::Aes128Gcm(c) => c.decrypt_in_place(n, b"", buf),
            Self::Aes256Gcm(c) => c.decrypt_in_place(n, b"", buf),
            Self::ChaCha20Poly1305(c) => c.decrypt_in_place(n, b"", buf),
        };
        result.map_err(|_| "AEAD authentication failed".to_string())
    }
}

fn stream_subkey(method: Method, key: &[u8], salt: &[u8]) -> Result<Vec<u8>, String> {
    check_key_and_salt(method, key, salt)?;
    match method.edition() {
        Edition::Sip022 => Ok(blake3_derive(method.key_len(), key, salt)),
        Edition::Sip004 => hkdf_sha1(key, salt, SS2017_SUBKEY_INFO, method.key_len()),
    }
}

// ---------------------------------------------------------------------------
// Chunk streams (shared by 2017 and 2022 ordinary chunks)
// ---------------------------------------------------------------------------

struct ChunkEncoder {
    cipher: AeadCipher,
    nonce: NonceCounter,
    salt: Vec<u8>,
    max_payload: usize,
    /// Scratch so a chunk's plaintext is sealed without allocating a second key.
    scratch: Vec<u8>,
}

impl ChunkEncoder {
    fn new(method: Method, key: &[u8], salt: &[u8]) -> Result<Self, String> {
        let subkey = stream_subkey(method, key, salt)?;
        let max_payload = match method.edition() {
            Edition::Sip004 => SS2017_MAX_CHUNK_PAYLOAD,
            Edition::Sip022 => MAX_CHUNK_PAYLOAD,
        };
        Ok(Self {
            cipher: AeadCipher::new(method.aead_kind(), &subkey)?,
            nonce: NonceCounter::new(NONCE_LEN),
            salt: salt.to_vec(),
            max_payload,
            scratch: Vec::new(),
        })
    }

    fn seal_owned(&mut self, plain: &[u8]) -> Result<Vec<u8>, String> {
        self.scratch.clear();
        self.scratch.reserve(plain.len() + TAG_LEN);
        self.scratch.extend_from_slice(plain);
        let nonce = self.nonce.take_nonce()?;
        self.cipher.seal_in_place(&nonce, &mut self.scratch)?;
        Ok(std::mem::take(&mut self.scratch))
    }

    fn encode_client_request(
        &mut self,
        timestamp_secs: u64,
        host: &str,
        port: u16,
        padding: &[u8],
        initial_payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        if padding.len() > MAX_PADDING_LEN {
            return Err(format!("request padding exceeds {MAX_PADDING_LEN} bytes"));
        }
        if padding.is_empty() && initial_payload.is_empty() {
            return Err("request must contain padding or initial payload".to_string());
        }
        let address = try_encode_target_address(host, port)?;
        let variable_len = address.len() + 2 + padding.len() + initial_payload.len();
        let variable_len_u16 = u16::try_from(variable_len)
            .map_err(|_| "request variable header exceeds 65535 bytes".to_string())?;
        let padding_len = u16::try_from(padding.len()).expect("padding cap fits u16");

        let mut fixed = Vec::with_capacity(11);
        fixed.push(HEADER_TYPE_CLIENT_STREAM);
        fixed.extend_from_slice(&timestamp_secs.to_be_bytes());
        fixed.extend_from_slice(&variable_len_u16.to_be_bytes());
        let sealed_fixed = self.seal_owned(&fixed)?;

        let mut variable = Vec::with_capacity(variable_len);
        variable.extend_from_slice(&address);
        variable.extend_from_slice(&padding_len.to_be_bytes());
        variable.extend_from_slice(padding);
        variable.extend_from_slice(initial_payload);
        let sealed_variable = self.seal_owned(&variable)?;

        let mut out =
            Vec::with_capacity(self.salt.len() + sealed_fixed.len() + sealed_variable.len());
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&sealed_fixed);
        out.extend_from_slice(&sealed_variable);
        Ok(out)
    }

    fn encode_server_response(
        &mut self,
        timestamp_secs: u64,
        request_salt: &[u8],
        initial_payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        if request_salt.len() != self.salt.len() {
            return Err(format!(
                "request salt must be {} bytes, got {}",
                self.salt.len(),
                request_salt.len()
            ));
        }
        let payload_len = u16::try_from(initial_payload.len())
            .map_err(|_| "initial response payload exceeds 65535 bytes".to_string())?;
        let mut fixed = Vec::with_capacity(11 + request_salt.len());
        fixed.push(HEADER_TYPE_SERVER_STREAM);
        fixed.extend_from_slice(&timestamp_secs.to_be_bytes());
        fixed.extend_from_slice(request_salt);
        fixed.extend_from_slice(&payload_len.to_be_bytes());
        let sealed_fixed = self.seal_owned(&fixed)?;
        let sealed_payload = self.seal_owned(initial_payload)?;
        let mut out =
            Vec::with_capacity(self.salt.len() + sealed_fixed.len() + sealed_payload.len());
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&sealed_fixed);
        out.extend_from_slice(&sealed_payload);
        Ok(out)
    }

    /// Encodes ordinary length+payload chunks. The caller writes the salt.
    fn encode_chunks(&mut self, payload: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
        if payload.is_empty() {
            return Ok(());
        }
        for chunk in payload.chunks(self.max_payload) {
            let len = u16::try_from(chunk.len()).expect("chunk cap fits u16");
            let sealed_len = self.seal_owned(&len.to_be_bytes())?;
            out.extend_from_slice(&sealed_len);
            let sealed_payload = self.seal_owned(chunk)?;
            out.extend_from_slice(&sealed_payload);
        }
        Ok(())
    }
}

struct ChunkDecoder {
    cipher: AeadCipher,
    nonce: NonceCounter,
    buf: Vec<u8>,
    pending_len: Option<usize>,
    failed: bool,
    max_payload: usize,
    scratch: Vec<u8>,
}

impl ChunkDecoder {
    fn new(method: Method, key: &[u8], salt: &[u8]) -> Result<Self, String> {
        let subkey = stream_subkey(method, key, salt)?;
        let max_payload = match method.edition() {
            Edition::Sip004 => SS2017_MAX_CHUNK_PAYLOAD,
            Edition::Sip022 => MAX_CHUNK_PAYLOAD,
        };
        Ok(Self {
            cipher: AeadCipher::new(method.aead_kind(), &subkey)?,
            nonce: NonceCounter::new(NONCE_LEN),
            buf: Vec::new(),
            pending_len: None,
            failed: false,
            max_payload,
            scratch: Vec::new(),
        })
    }

    fn open_owned(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        self.scratch.clear();
        self.scratch.reserve(ciphertext.len());
        self.scratch.extend_from_slice(ciphertext);
        let nonce = self.nonce.take_nonce()?;
        self.cipher.open_in_place(&nonce, &mut self.scratch)?;
        Ok(std::mem::take(&mut self.scratch))
    }

    /// Decrypts every complete chunk currently buffered. Partial frames stay in `buf`.
    fn drain_chunks(&mut self, out: &mut Vec<u8>) -> Result<(), String> {
        let mut consumed = 0usize;
        loop {
            match self.pending_len {
                None => {
                    let header_len = LENGTH_FIELD_LEN + TAG_LEN;
                    if self.buf.len() - consumed < header_len {
                        break;
                    }
                    let header = self.buf[consumed..consumed + header_len].to_vec();
                    let plain = self.open_owned(&header)?;
                    let len_bytes: [u8; LENGTH_FIELD_LEN] = plain
                        .as_slice()
                        .try_into()
                        .map_err(|_| "decrypted length field has wrong size".to_string())?;
                    let len = usize::from(u16::from_be_bytes(len_bytes));
                    if len > self.max_payload {
                        return Err(format!(
                            "chunk length {len} exceeds maximum {}",
                            self.max_payload
                        ));
                    }
                    consumed += header_len;
                    self.pending_len = Some(len);
                }
                Some(payload_len) => {
                    let total = payload_len + TAG_LEN;
                    if self.buf.len() - consumed < total {
                        break;
                    }
                    let body = self.buf[consumed..consumed + total].to_vec();
                    let plain = self.open_owned(&body)?;
                    out.extend_from_slice(&plain);
                    consumed += total;
                    self.pending_len = None;
                }
            }
        }
        if consumed != 0 {
            self.buf.drain(..consumed);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// SS2022 encoder / decoder (existing API, now including AES-128-GCM)
// ---------------------------------------------------------------------------

/// Encrypts a client-to-server or server-to-client TCP byte stream into SIP022 chunks.
pub struct Ss2022Encoder {
    inner: ChunkEncoder,
}

impl Ss2022Encoder {
    /// Creates an encoder. `salt` must be `key_len(method)` bytes and random per connection.
    pub fn new(method: Ss2022Method, psk: &[u8], salt: &[u8]) -> Result<Self, String> {
        Ok(Self {
            inner: ChunkEncoder::new(method.method(), psk, salt)?,
        })
    }

    /// Encodes the client's SIP022 opening request: salt + encrypted fixed header +
    /// encrypted variable header. Padding must be 0..=900 bytes; when it is empty,
    /// initial payload must be non-empty. Fixed-header length counts variable-header
    /// plaintext, not the AEAD tag.
    pub fn encode_client_request_header(
        &mut self,
        timestamp_secs: u64,
        target: &Ss2022TargetAddress,
        padding: &[u8],
        initial_payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        self.inner.encode_client_request(
            timestamp_secs,
            &target.host,
            target.port,
            padding,
            initial_payload,
        )
    }

    /// Encodes the server's fixed response header followed by its first payload chunk.
    /// Its embedded request salt correlates the response to the client's connection.
    /// The first-payload length is represented in the fixed header itself.
    pub fn encode_server_response_header(
        &mut self,
        timestamp_secs: u64,
        request_salt: &[u8],
        initial_payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        self.inner
            .encode_server_response(timestamp_secs, request_salt, initial_payload)
    }

    /// Encrypts `payload` into one or more ordinary data chunks. Returns empty for empty input.
    pub fn encode(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_count = payload.len() / self.inner.max_payload
            + usize::from(payload.len() % self.inner.max_payload != 0);
        let mut out =
            Vec::with_capacity(payload.len() + chunk_count * (LENGTH_FIELD_LEN + TAG_LEN * 2));
        self.inner.encode_chunks(payload, &mut out)?;
        Ok(out)
    }
}

/// Decrypts a SIP022 TCP byte stream. Input may arrive in any split, and partial chunks are buffered.
///
/// After any authentication or framing error the decoder refuses further input.
pub struct Ss2022Decoder {
    inner: ChunkDecoder,
}

impl Ss2022Decoder {
    /// Creates a decoder. `salt` is the `key_len(method)`-byte salt read from the start of the stream.
    pub fn new(method: Ss2022Method, psk: &[u8], salt: &[u8]) -> Result<Self, String> {
        Ok(Self {
            inner: ChunkDecoder::new(method.method(), psk, salt)?,
        })
    }

    /// Reads a complete client opening from the wire (salt + fixed header + variable
    /// header), validates its timestamp/type/address/padding, and returns a decoder
    /// positioned at the next nonce with any trailing ciphertext buffered. The caller
    /// must provide the protocol's one-shot initial header read in `wire`.
    pub fn from_client_request(
        method: Ss2022Method,
        psk: &[u8],
        wire: &[u8],
        now_secs: u64,
    ) -> Result<(Self, Ss2022ClientRequestHeader), String> {
        let salt_len = key_len(method);
        let fixed_cipher_len = 1 + 8 + 2 + TAG_LEN;
        if wire.len() < salt_len + fixed_cipher_len {
            return Err("truncated client request fixed header".to_string());
        }
        let salt = &wire[..salt_len];
        let request_salt = salt.to_vec();
        let mut decoder = Self::new(method, psk, salt)?;
        let fixed_end = salt_len + fixed_cipher_len;
        let fixed = decoder.inner.open_owned(&wire[salt_len..fixed_end])?;
        if fixed.len() != 11 || fixed[0] != HEADER_TYPE_CLIENT_STREAM {
            return Err("invalid client request fixed header type or size".to_string());
        }
        let timestamp_secs =
            u64::from_be_bytes(fixed[1..9].try_into().expect("fixed header checked"));
        if !timestamp_ok(timestamp_secs, now_secs) {
            return Err(format!(
                "request timestamp {timestamp_secs} is outside allowed window"
            ));
        }
        let variable_len = usize::from(u16::from_be_bytes([fixed[9], fixed[10]]));
        let variable_cipher_len = variable_len + TAG_LEN;
        let variable_end = fixed_end
            .checked_add(variable_cipher_len)
            .ok_or_else(|| "request variable header length overflow".to_string())?;
        if wire.len() < variable_end {
            return Err("truncated client request variable header".to_string());
        }
        let variable = decoder.inner.open_owned(&wire[fixed_end..variable_end])?;
        let (target, address_len) = decode_target_address(&variable)?;
        if variable.len() < address_len + 2 {
            return Err("missing request padding length".to_string());
        }
        let padding_len = usize::from(u16::from_be_bytes([
            variable[address_len],
            variable[address_len + 1],
        ]));
        if padding_len > MAX_PADDING_LEN {
            return Err(format!("request padding exceeds {MAX_PADDING_LEN} bytes"));
        }
        let padding_start = address_len + 2;
        let payload_start = padding_start + padding_len;
        if variable.len() < payload_start {
            return Err("request padding extends beyond variable header".to_string());
        }
        let padding = variable[padding_start..payload_start].to_vec();
        let initial_payload = variable[payload_start..].to_vec();
        if padding.is_empty() && initial_payload.is_empty() {
            return Err("request must contain padding or initial payload".to_string());
        }
        decoder.inner.buf.extend_from_slice(&wire[variable_end..]);
        Ok((
            decoder,
            Ss2022ClientRequestHeader {
                timestamp_secs,
                request_salt,
                target,
                padding,
                initial_payload,
            },
        ))
    }

    /// Reads a complete server opening (salt + fixed header + first payload), checks
    /// the stream type, timestamp, and echoed client request salt, and returns a
    /// decoder ready for later length/payload chunks.
    pub fn from_server_response(
        method: Ss2022Method,
        psk: &[u8],
        expected_request_salt: &[u8],
        wire: &[u8],
        now_secs: u64,
    ) -> Result<(Self, Ss2022ServerResponseHeader), String> {
        let salt_len = key_len(method);
        if expected_request_salt.len() != salt_len {
            return Err(format!("expected request salt must be {salt_len} bytes"));
        }
        let fixed_plain_len = 1 + 8 + salt_len + 2;
        let fixed_cipher_len = fixed_plain_len + TAG_LEN;
        if wire.len() < salt_len + fixed_cipher_len {
            return Err("truncated server response fixed header".to_string());
        }
        let salt = &wire[..salt_len];
        let mut decoder = Self::new(method, psk, salt)?;
        let fixed_end = salt_len + fixed_cipher_len;
        let fixed = decoder.inner.open_owned(&wire[salt_len..fixed_end])?;
        if fixed.len() != fixed_plain_len || fixed[0] != HEADER_TYPE_SERVER_STREAM {
            return Err("invalid server response fixed header type or size".to_string());
        }
        let timestamp_secs =
            u64::from_be_bytes(fixed[1..9].try_into().expect("fixed header checked"));
        if !timestamp_ok(timestamp_secs, now_secs) {
            return Err(format!(
                "response timestamp {timestamp_secs} is outside allowed window"
            ));
        }
        let request_salt_end = 9 + salt_len;
        let request_salt = fixed[9..request_salt_end].to_vec();
        if request_salt != expected_request_salt {
            return Err("server response request salt does not match client request".to_string());
        }
        let payload_len = usize::from(u16::from_be_bytes([
            fixed[request_salt_end],
            fixed[request_salt_end + 1],
        ]));
        let payload_end = fixed_end
            .checked_add(payload_len + TAG_LEN)
            .ok_or_else(|| "response payload length overflow".to_string())?;
        if wire.len() < payload_end {
            return Err("truncated server response initial payload".to_string());
        }
        let initial_payload = decoder.inner.open_owned(&wire[fixed_end..payload_end])?;
        decoder.inner.buf.extend_from_slice(&wire[payload_end..]);
        Ok((
            decoder,
            Ss2022ServerResponseHeader {
                timestamp_secs,
                request_salt,
                initial_payload,
            },
        ))
    }

    /// Feeds ciphertext and returns all plaintext from chunks that are now complete.
    pub fn decode(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        if self.inner.failed {
            return Err("stream already failed authentication".to_string());
        }
        self.inner.buf.extend_from_slice(input);
        let mut out = Vec::new();
        match self.inner.drain_chunks(&mut out) {
            Ok(()) => Ok(out),
            Err(e) => {
                self.inner.failed = true;
                Err(e)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// SS2017 stream (independent of SIP022 headers)
// ---------------------------------------------------------------------------

/// One direction of a SIP004 TCP stream: salt, then length/payload chunks.
///
/// The first `encode` on a request stream should be address || payload. This type
/// does not insert a SIP022 timestamp or typed header.
pub struct Ss2017Stream {
    inner: ChunkEncoder,
    salt_written: bool,
}

impl Ss2017Stream {
    pub fn new(method: Ss2017Method, key: &[u8], salt: &[u8]) -> Result<Self, String> {
        Ok(Self {
            inner: ChunkEncoder::new(method.method(), key, salt)?,
            salt_written: false,
        })
    }

    /// Encodes `payload` as SIP004 chunks. The salt is prepended on the first call.
    pub fn encode(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(
            payload.len() + LENGTH_FIELD_LEN + TAG_LEN * 2 + self.inner.salt.len(),
        );
        if !self.salt_written {
            out.extend_from_slice(&self.inner.salt);
            self.salt_written = true;
        }
        self.inner.encode_chunks(payload, &mut out)?;
        Ok(out)
    }

    /// First client record: salt || chunks(SOCKS address || payload).
    pub fn encode_request(
        &mut self,
        host: &str,
        port: u16,
        payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        if self.salt_written {
            return Err("request header already written".to_string());
        }
        let mut plain = try_encode_target_address(host, port)?;
        plain.extend_from_slice(payload);
        self.encode(&plain)
    }
}

/// Incremental SIP004 decoder. Feed arbitrary splits; complete chunk plaintext is returned.
///
/// Authentication or length-cap failure is permanent.
pub struct Ss2017Decoder {
    /// `None` until the salt has been read and the session cipher is derived.
    inner: Option<ChunkDecoder>,
    /// Holds the master key until the salt arrives, then stays empty.
    key: Vec<u8>,
    pending: Vec<u8>,
    salt_len: usize,
    failed: bool,
}

impl Ss2017Decoder {
    pub fn new(method: Ss2017Method, key: &[u8]) -> Result<Self, String> {
        let salt_len = ss2017_key_len(method);
        if key.len() != salt_len {
            return Err(format!("key must be {salt_len} bytes, got {}", key.len()));
        }
        Ok(Self {
            inner: None,
            key: key.to_vec(),
            pending: Vec::new(),
            salt_len,
            failed: false,
        })
    }

    pub fn decode(&mut self, method: Ss2017Method, input: &[u8]) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("stream already failed authentication".to_string());
        }
        if ss2017_key_len(method) != self.salt_len {
            self.failed = true;
            return Err("decoder method does not match its key".to_string());
        }
        self.pending.extend_from_slice(input);
        if self.inner.is_none() {
            if self.pending.len() < self.salt_len {
                return Ok(Vec::new());
            }
            let salt = self.pending[..self.salt_len].to_vec();
            let rest = self.pending[self.salt_len..].to_vec();
            match ChunkDecoder::new(method.method(), &self.key, &salt) {
                Ok(mut dec) => {
                    dec.buf = rest;
                    self.inner = Some(dec);
                    self.pending.clear();
                    self.key.clear();
                }
                Err(e) => {
                    self.failed = true;
                    return Err(e);
                }
            }
        } else if !self.pending.is_empty() {
            let extra = std::mem::take(&mut self.pending);
            let Some(dec) = self.inner.as_mut() else {
                self.failed = true;
                return Err("codec is not armed".to_string());
            };
            dec.buf.extend_from_slice(&extra);
        }
        let Some(dec) = self.inner.as_mut() else {
            self.failed = true;
            return Err("codec is not armed".to_string());
        };
        let mut out = Vec::new();
        match dec.drain_chunks(&mut out) {
            Ok(()) => Ok(out),
            Err(e) => {
                dec.failed = true;
                self.failed = true;
                Err(e)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime TCP codecs
// ---------------------------------------------------------------------------

enum ClientPhase {
    /// 2022: opening header not yet written.
    Sip022Fresh,
    /// 2017: salt not yet written.
    Sip004Fresh,
    Streaming,
}

/// Client TCP codec. Produces the opening record and then encodes further plaintext
/// and decodes the peer stream.
///
/// For SIP022, [`Self::open_request`] writes the typed header. For SIP004 it writes
/// salt || chunks(address || payload). Later [`Self::encode`] calls emit ordinary chunks.
/// [`Self::decode`] understands a SIP022 server opening (fixed header + first payload)
/// and then ordinary chunks, or a SIP004 salt + chunks. A tag failure sticks.
pub struct TcpClientCodec {
    method: Method,
    key: Vec<u8>,
    salt: Vec<u8>,
    encoder: ChunkEncoder,
    decoder: Option<ChunkDecoder>,
    phase: ClientPhase,
    /// Bytes of the peer stream seen before its salt/header is complete.
    peer_buf: Vec<u8>,
    peer_header_done: bool,
    /// SIP022 response fixed header already authenticated, plus the payload length it announced.
    /// Kept so a short read does not re-open that header and burn a nonce.
    peer_fixed: Option<(ChunkDecoder, usize)>,
    failed: bool,
}

impl TcpClientCodec {
    /// `salt` is this direction's salt (request salt). It must be `method.salt_len()` bytes.
    pub fn new(method: Method, key: &[u8], salt: &[u8]) -> Result<Self, String> {
        let encoder = ChunkEncoder::new(method, key, salt)?;
        Ok(Self {
            method,
            key: key.to_vec(),
            salt: salt.to_vec(),
            encoder,
            decoder: None,
            phase: match method.edition() {
                Edition::Sip022 => ClientPhase::Sip022Fresh,
                Edition::Sip004 => ClientPhase::Sip004Fresh,
            },
            peer_buf: Vec::new(),
            peer_header_done: false,
            peer_fixed: None,
            failed: false,
        })
    }

    pub fn method(&self) -> Method {
        self.method
    }

    /// Opening client record.
    ///
    /// SIP022: salt || fixed header || variable header (address, padding, initial payload).
    /// SIP004: salt || chunks(address || initial payload). Padding is rejected for SIP004
    /// because that edition has no padding field; pass an empty slice.
    pub fn open_request(
        &mut self,
        timestamp_secs: u64,
        host: &str,
        port: u16,
        padding: &[u8],
        initial_payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("codec already failed".to_string());
        }
        match self.phase {
            ClientPhase::Streaming => Err("request already opened".to_string()),
            ClientPhase::Sip022Fresh => {
                let wire = self.encoder.encode_client_request(
                    timestamp_secs,
                    host,
                    port,
                    padding,
                    initial_payload,
                )?;
                self.phase = ClientPhase::Streaming;
                Ok(wire)
            }
            ClientPhase::Sip004Fresh => {
                if !padding.is_empty() {
                    return Err("SIP004 has no request padding".to_string());
                }
                let mut plain = try_encode_target_address(host, port)?;
                plain.extend_from_slice(initial_payload);
                let mut out = Vec::with_capacity(self.salt.len() + plain.len() + 64);
                out.extend_from_slice(&self.salt);
                self.encoder.encode_chunks(&plain, &mut out)?;
                self.phase = ClientPhase::Streaming;
                Ok(out)
            }
        }
    }

    /// Encrypts further plaintext into ordinary chunks. Empty input yields empty output.
    pub fn encode(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("codec already failed".to_string());
        }
        if !matches!(self.phase, ClientPhase::Streaming) {
            return Err("open the request before encoding payload".to_string());
        }
        let mut out = Vec::with_capacity(payload.len() + 64);
        self.encoder.encode_chunks(payload, &mut out)?;
        Ok(out)
    }

    /// Decrypts peer bytes. For SIP022 the first complete record is the server opening
    /// header; its initial payload is returned together with any following chunk plaintext.
    /// For SIP004 the salt is consumed and chunk plaintext (which starts with no extra
    /// header on the response stream) is returned.
    pub fn decode(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("codec already failed".to_string());
        }
        let result = self.decode_inner(input);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn decode_inner(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        if self.peer_header_done {
            return self
                .decoder
                .as_mut()
                .expect("decoder armed")
                .decode_feed(input);
        }
        self.peer_buf.extend_from_slice(input);
        match self.method.edition() {
            Edition::Sip004 => {
                let salt_len = self.method.salt_len();
                if self.peer_buf.len() < salt_len {
                    return Ok(Vec::new());
                }
                let salt = self.peer_buf[..salt_len].to_vec();
                let rest = self.peer_buf[salt_len..].to_vec();
                self.peer_buf.clear();
                let mut dec = ChunkDecoder::new(self.method, &self.key, &salt)?;
                let mut out = Vec::new();
                dec.buf = rest;
                dec.drain_chunks(&mut out)?;
                self.decoder = Some(dec);
                self.peer_header_done = true;
                Ok(out)
            }
            Edition::Sip022 => self.decode_sip022_server_opening(),
        }
    }

    fn decode_sip022_server_opening(&mut self) -> Result<Vec<u8>, String> {
        let salt_len = self.method.salt_len();
        let fixed_plain_len = 1 + 8 + salt_len + 2;
        let fixed_cipher_len = fixed_plain_len + TAG_LEN;
        if self.peer_fixed.is_none() {
            if self.peer_buf.len() < salt_len + fixed_cipher_len {
                return Ok(Vec::new());
            }
            let salt = self.peer_buf[..salt_len].to_vec();
            let mut dec = ChunkDecoder::new(self.method, &self.key, &salt)?;
            let fixed = dec.open_owned(&self.peer_buf[salt_len..salt_len + fixed_cipher_len])?;
            if fixed.len() != fixed_plain_len || fixed[0] != HEADER_TYPE_SERVER_STREAM {
                return Err("invalid server response fixed header type or size".to_string());
            }
            let echoed = &fixed[9..9 + salt_len];
            if echoed != self.salt.as_slice() {
                return Err(
                    "server response request salt does not match client request".to_string()
                );
            }
            let payload_len = usize::from(u16::from_be_bytes([
                fixed[9 + salt_len],
                fixed[9 + salt_len + 1],
            ]));
            let rest = self.peer_buf[salt_len + fixed_cipher_len..].to_vec();
            self.peer_buf = rest;
            self.peer_fixed = Some((dec, payload_len));
        }
        let payload_len = self.peer_fixed.as_ref().expect("fixed header stored").1;
        if self.peer_buf.len() < payload_len + TAG_LEN {
            return Ok(Vec::new());
        }
        let (mut dec, payload_len) = self.peer_fixed.take().expect("fixed header stored");
        let initial = dec.open_owned(&self.peer_buf[..payload_len + TAG_LEN])?;
        let rest = self.peer_buf[payload_len + TAG_LEN..].to_vec();
        self.peer_buf.clear();
        dec.buf = rest;
        let mut out = Vec::with_capacity(initial.len() + dec.buf.len());
        out.extend_from_slice(&initial);
        dec.drain_chunks(&mut out)?;
        self.decoder = Some(dec);
        self.peer_header_done = true;
        Ok(out)
    }
}

impl ChunkDecoder {
    fn decode_feed(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("stream already failed authentication".to_string());
        }
        self.buf.extend_from_slice(input);
        let mut out = Vec::new();
        match self.drain_chunks(&mut out) {
            Ok(()) => Ok(out),
            Err(e) => {
                self.failed = true;
                Err(e)
            }
        }
    }
}

/// What a server learned from a client opening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedRequest {
    pub target: TargetAddress,
    /// SIP022 only. Zero for SIP004.
    pub timestamp_secs: u64,
    /// Client salt. Empty until the salt has been seen; always set once `OpenedRequest` is returned.
    pub request_salt: Vec<u8>,
    pub padding: Vec<u8>,
    /// Plaintext that followed the target address inside the opening.
    pub initial_payload: Vec<u8>,
}

enum ServerPhase {
    NeedSalt,
    /// SIP022 fixed header already decrypted. Timestamp and request salt stay here.
    Sip022NeedVariable {
        variable_len: usize,
        timestamp_secs: u64,
        request_salt: Vec<u8>,
    },
    /// SIP004 plaintext starts with the target address, which may span chunks.
    Sip004NeedAddress {
        pending: Vec<u8>,
        request_salt: Vec<u8>,
    },
    Streaming,
}

/// Server TCP codec. Accepts an arbitrarily split client byte stream, then yields the
/// target and subsequent plaintext. [`Self::encode_response`] starts the reply stream.
///
/// Fail-closed: a bad tag, bad header, or overlong chunk permanently rejects the codec.
pub struct TcpServerCodec {
    method: Method,
    key: Vec<u8>,
    response_salt: Vec<u8>,
    decoder: Option<ChunkDecoder>,
    encoder: Option<ChunkEncoder>,
    buf: Vec<u8>,
    phase: ServerPhase,
    opened: bool,
    response_started: bool,
    failed: bool,
    now_secs: u64,
    /// Client salt echoed in the SIP022 response fixed header.
    stored_request_salt: Option<Vec<u8>>,
}

impl TcpServerCodec {
    /// `response_salt` is the salt this server will use on its reply stream.
    /// `now_secs` is the clock used to check a SIP022 request timestamp.
    pub fn new(
        method: Method,
        key: &[u8],
        response_salt: &[u8],
        now_secs: u64,
    ) -> Result<Self, String> {
        let expected = method.key_len();
        if key.len() != expected {
            return Err(format!("key must be {expected} bytes, got {}", key.len()));
        }
        if response_salt.len() != expected {
            return Err(format!(
                "response salt must be {expected} bytes, got {}",
                response_salt.len()
            ));
        }
        Ok(Self {
            method,
            key: key.to_vec(),
            response_salt: response_salt.to_vec(),
            decoder: None,
            encoder: None,
            buf: Vec::new(),
            phase: ServerPhase::NeedSalt,
            opened: false,
            response_started: false,
            failed: false,
            now_secs,
            stored_request_salt: None,
        })
    }

    pub fn method(&self) -> Method {
        self.method
    }

    /// Feeds client ciphertext. Returns `Some` exactly once, when the target address
    /// (and SIP022 header) has been authenticated. Later calls return `None` and the
    /// plaintext is retrieved with [`Self::decode`].
    pub fn push(&mut self, input: &[u8]) -> Result<Option<OpenedRequest>, String> {
        if self.failed {
            return Err("codec already failed".to_string());
        }
        let result = self.push_inner(input);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn push_inner(&mut self, input: &[u8]) -> Result<Option<OpenedRequest>, String> {
        if self.opened {
            if let Some(dec) = self.decoder.as_mut() {
                dec.buf.extend_from_slice(input);
            }
            return Ok(None);
        }
        self.buf.extend_from_slice(input);
        match self.method.edition() {
            Edition::Sip004 => self.push_sip004(),
            Edition::Sip022 => self.push_sip022(),
        }
    }

    fn push_sip004(&mut self) -> Result<Option<OpenedRequest>, String> {
        let salt_len = self.method.salt_len();
        if self.decoder.is_none() {
            if self.buf.len() < salt_len {
                return Ok(None);
            }
            let salt = self.buf[..salt_len].to_vec();
            let rest = self.buf[salt_len..].to_vec();
            let mut dec = ChunkDecoder::new(self.method, &self.key, &salt)?;
            dec.buf = rest;
            self.decoder = Some(dec);
            self.phase = ServerPhase::Sip004NeedAddress {
                pending: Vec::new(),
                request_salt: salt,
            };
            self.buf.clear();
        } else if !self.buf.is_empty() {
            let extra = std::mem::take(&mut self.buf);
            let Some(decoder) = self.decoder.as_mut() else {
                self.failed = true;
                return Err("codec is not armed".to_string());
            };
            decoder.buf.extend_from_slice(&extra);
        }
        let mut plain = Vec::new();
        let Some(decoder) = self.decoder.as_mut() else {
            self.failed = true;
            return Err("codec is not armed".to_string());
        };
        decoder.drain_chunks(&mut plain)?;
        let (pending, request_salt) = match &mut self.phase {
            ServerPhase::Sip004NeedAddress {
                pending,
                request_salt,
            } => (pending, request_salt),
            _ => return Err("unexpected SIP004 server phase".to_string()),
        };
        pending.extend_from_slice(&plain);
        match decode_target_address(pending) {
            Ok((target, n)) => {
                let initial_payload = pending[n..].to_vec();
                let request_salt = request_salt.clone();
                self.phase = ServerPhase::Streaming;
                self.opened = true;
                Ok(Some(OpenedRequest {
                    target,
                    timestamp_secs: 0,
                    request_salt,
                    padding: Vec::new(),
                    initial_payload,
                }))
            }
            Err(e) => {
                if address_might_still_grow(pending) {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    fn push_sip022(&mut self) -> Result<Option<OpenedRequest>, String> {
        let salt_len = self.method.salt_len();
        match &self.phase {
            ServerPhase::NeedSalt => {
                let fixed_cipher_len = 1 + 8 + 2 + TAG_LEN;
                if self.buf.len() < salt_len + fixed_cipher_len {
                    return Ok(None);
                }
                let salt = self.buf[..salt_len].to_vec();
                let mut dec = ChunkDecoder::new(self.method, &self.key, &salt)?;
                let fixed = dec.open_owned(&self.buf[salt_len..salt_len + fixed_cipher_len])?;
                if fixed.len() != 11 || fixed[0] != HEADER_TYPE_CLIENT_STREAM {
                    return Err("invalid client request fixed header type or size".to_string());
                }
                let timestamp_secs =
                    u64::from_be_bytes(fixed[1..9].try_into().expect("fixed header checked"));
                if !timestamp_ok(timestamp_secs, self.now_secs) {
                    return Err(format!(
                        "request timestamp {timestamp_secs} is outside allowed window"
                    ));
                }
                let variable_len = usize::from(u16::from_be_bytes([fixed[9], fixed[10]]));
                let rest = self.buf[salt_len + fixed_cipher_len..].to_vec();
                dec.buf = rest;
                self.decoder = Some(dec);
                self.buf.clear();
                self.phase = ServerPhase::Sip022NeedVariable {
                    variable_len,
                    timestamp_secs,
                    request_salt: salt,
                };
                self.finish_sip022_variable()
            }
            ServerPhase::Sip022NeedVariable { .. } => {
                let extra = std::mem::take(&mut self.buf);
                if let Some(dec) = self.decoder.as_mut() {
                    dec.buf.extend_from_slice(&extra);
                }
                self.finish_sip022_variable()
            }
            ServerPhase::Streaming | ServerPhase::Sip004NeedAddress { .. } => Ok(None),
        }
    }

    fn finish_sip022_variable(&mut self) -> Result<Option<OpenedRequest>, String> {
        let (variable_len, timestamp_secs, request_salt) = match &self.phase {
            ServerPhase::Sip022NeedVariable {
                variable_len,
                timestamp_secs,
                request_salt,
            } => (*variable_len, *timestamp_secs, request_salt.clone()),
            _ => return Err("unexpected SIP022 server phase".to_string()),
        };
        let dec = self.decoder.as_mut().expect("armed");
        let need = variable_len + TAG_LEN;
        if dec.buf.len() < need {
            return Ok(None);
        }
        let frame = dec.buf[..need].to_vec();
        let variable = dec.open_owned(&frame)?;
        let rest = dec.buf[need..].to_vec();
        dec.buf = rest;
        let (target, address_len) = decode_target_address(&variable)?;
        if variable.len() < address_len + 2 {
            return Err("missing request padding length".to_string());
        }
        let padding_len = usize::from(u16::from_be_bytes([
            variable[address_len],
            variable[address_len + 1],
        ]));
        if padding_len > MAX_PADDING_LEN {
            return Err(format!("request padding exceeds {MAX_PADDING_LEN} bytes"));
        }
        let padding_start = address_len + 2;
        let payload_start = padding_start + padding_len;
        if variable.len() < payload_start {
            return Err("request padding extends beyond variable header".to_string());
        }
        let padding = variable[padding_start..payload_start].to_vec();
        let initial_payload = variable[payload_start..].to_vec();
        if padding.is_empty() && initial_payload.is_empty() {
            return Err("request must contain padding or initial payload".to_string());
        }
        self.stored_request_salt = Some(request_salt.clone());
        self.phase = ServerPhase::Streaming;
        self.opened = true;
        Ok(Some(OpenedRequest {
            target,
            timestamp_secs,
            request_salt,
            padding,
            initial_payload,
        }))
    }

    /// Plaintext from chunks completed by the latest [`Self::push`] calls, after the
    /// opening has been returned. Empty when the opening is not done or no chunk is complete.
    pub fn decode(&mut self) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("codec already failed".to_string());
        }
        if !self.opened {
            return Ok(Vec::new());
        }
        let dec = self.decoder.as_mut().expect("opened");
        if dec.failed {
            self.failed = true;
            return Err("stream already failed authentication".to_string());
        }
        let mut out = Vec::new();
        match dec.drain_chunks(&mut out) {
            Ok(()) => Ok(out),
            Err(e) => {
                dec.failed = true;
                self.failed = true;
                Err(e)
            }
        }
    }

    /// First server record plus `payload` as its initial payload.
    ///
    /// SIP022: response salt || fixed header (echoing the client salt) || AEAD(payload).
    /// SIP004: response salt || chunks(payload). Further replies go through [`Self::encode`].
    pub fn encode_response(
        &mut self,
        timestamp_secs: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("codec already failed".to_string());
        }
        if !self.opened {
            return Err("request not open".to_string());
        }
        if self.response_started {
            return Err("response already started".to_string());
        }
        let enc = ChunkEncoder::new(self.method, &self.key, &self.response_salt)?;
        self.encoder = Some(enc);
        self.response_started = true;
        match self.method.edition() {
            Edition::Sip004 => {
                let enc = self.encoder.as_mut().expect("started");
                let mut out = Vec::with_capacity(self.response_salt.len() + payload.len() + 64);
                out.extend_from_slice(&self.response_salt);
                enc.encode_chunks(payload, &mut out)?;
                Ok(out)
            }
            Edition::Sip022 => {
                let request_salt = self
                    .stored_request_salt
                    .clone()
                    .ok_or_else(|| "missing client request salt".to_string())?;
                self.encoder
                    .as_mut()
                    .expect("started")
                    .encode_server_response(timestamp_secs, &request_salt, payload)
            }
        }
    }

    /// Further response plaintext, after [`Self::encode_response`].
    pub fn encode(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("codec already failed".to_string());
        }
        let enc = self
            .encoder
            .as_mut()
            .ok_or_else(|| "response not started".to_string())?;
        let mut out = Vec::with_capacity(payload.len() + 64);
        enc.encode_chunks(payload, &mut out)?;
        Ok(out)
    }
}

fn address_might_still_grow(buf: &[u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    match buf[0] {
        0x01 => buf.len() < 1 + 4 + 2,
        0x04 => buf.len() < 1 + 16 + 2,
        0x03 => {
            if buf.len() < 2 {
                return true;
            }
            let name_len = usize::from(buf[1]);
            if name_len == 0 {
                return false;
            }
            buf.len() < 2 + name_len + 2
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// UDP
// ---------------------------------------------------------------------------

/// One decrypted UDP datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpMessage {
    pub session_id: [u8; 8],
    /// Peer session id echoed by a SIP022 server packet. Zero for requests and for SIP004.
    pub client_session_id: [u8; 8],
    pub packet_id: u64,
    pub timestamp_secs: u64,
    pub padding: Vec<u8>,
    pub target: TargetAddress,
    pub payload: Vec<u8>,
}

/// Encrypts and decrypts one UDP association.
///
/// SIP004: every packet carries its own salt. SIP022: `client_session_id` /
/// `server_session_id` are fixed for the association and packet ids increment.
/// AES-GCM seals the separate header with AES-ECB under the PSK; ChaCha uses a
/// random 24-byte nonce and XChaCha20-Poly1305 under the PSK. See the module docs
/// for the exact byte layout.
///
/// A server does not know the client session id when the association is created.
/// [`UdpCipher::decrypt`] of a client request (`expect_client = true`) binds it on
/// the first successful authentication and rejects a different id afterwards.
/// [`UdpCipher::encrypt_response`] echoes the bound id. Neither operation replaces
/// the cipher or restarts `server_packet_id`, so an AES nonce derived from the
/// server session id and packet id is never reused.
pub struct UdpCipher {
    method: Method,
    key: Vec<u8>,
    client_session_id: [u8; 8],
    /// Set once a SIP022 client request has authenticated, or once this cipher
    /// has encrypted a request under its constructor id. Until then a server
    /// treats `client_session_id` as unknown and learns it from the first good
    /// request. Responses are refused while this is false.
    client_session_locked: bool,
    server_session_id: [u8; 8],
    client_packet_id: u64,
    server_packet_id: u64,
    /// Reused AEAD for the current SIP022 AES session id. Rebuilt if the id changes.
    aes_session: Option<([u8; 8], AeadCipher)>,
    chacha: Option<XChaCha20Poly1305>,
    scratch: Vec<u8>,
}

impl UdpCipher {
    /// `client_session_id` is the random id the client keeps for one association.
    /// A client passes the id it generated. A server that has not yet seen a
    /// request may pass any placeholder: the first authenticated client request
    /// replaces it, and a later request with a different id is rejected. The
    /// placeholder is not authoritative until [`Self::encrypt_request`] or that
    /// decryption locks it.
    /// `server_session_id` is the random id the server keeps for its replies.
    /// SIP004 ignores both.
    pub fn new(
        method: Method,
        key: &[u8],
        client_session_id: [u8; 8],
        server_session_id: [u8; 8],
    ) -> Result<Self, String> {
        let expected = method.key_len();
        if key.len() != expected {
            return Err(format!("key must be {expected} bytes, got {}", key.len()));
        }
        let chacha = if matches!(method, Method::Chacha20Poly1305_2022) {
            Some(
                XChaCha20Poly1305::new_from_slice(key)
                    .map_err(|_| "invalid XChaCha20-Poly1305 key length".to_string())?,
            )
        } else {
            None
        };
        Ok(Self {
            method,
            key: key.to_vec(),
            client_session_id,
            client_session_locked: false,
            server_session_id,
            client_packet_id: 0,
            server_packet_id: 0,
            aes_session: None,
            chacha,
            scratch: Vec::new(),
        })
    }

    pub fn method(&self) -> Method {
        self.method
    }

    pub fn client_session_id(&self) -> [u8; 8] {
        self.client_session_id
    }

    pub fn server_session_id(&self) -> [u8; 8] {
        self.server_session_id
    }

    /// Next client packet id that [`Self::encrypt_request`] will use.
    pub fn client_packet_id(&self) -> u64 {
        self.client_packet_id
    }

    /// Next server packet id that [`Self::encrypt_response`] will use.
    pub fn server_packet_id(&self) -> u64 {
        self.server_packet_id
    }

    /// Client → server datagram.
    ///
    /// `nonce24` is required for `2022-blake3-chacha20-poly1305` (24 random bytes) and
    /// ignored otherwise. `salt` is required for SIP004 (key-length random bytes) and
    /// ignored for SIP022. Padding must be ≤ 900 bytes; SIP004 requires it empty.
    #[allow(clippy::too_many_arguments)]
    pub fn encrypt_request(
        &mut self,
        timestamp_secs: u64,
        host: &str,
        port: u16,
        padding: &[u8],
        payload: &[u8],
        salt: &[u8],
        nonce24: &[u8],
    ) -> Result<Vec<u8>, String> {
        let packet_id = self.client_packet_id;
        let next_packet_id = self
            .client_packet_id
            .checked_add(1)
            .ok_or_else(|| "client packet id exhausted".to_string())?;
        let packet = self.encrypt_packet(
            true,
            self.client_session_id,
            packet_id,
            timestamp_secs,
            host,
            port,
            padding,
            payload,
            salt,
            nonce24,
        )?;
        // A request is sent under the constructor's client session id, so that
        // id is the identity of this association from here on. Lock only after
        // the packet exists; a failed seal must not consume the packet id.
        if self.method.is_2022() {
            self.client_session_locked = true;
        }
        self.client_packet_id = next_packet_id;
        Ok(packet)
    }

    /// Server → client datagram. Same salt/nonce rules as [`Self::encrypt_request`].
    ///
    /// The response body echoes the client session id bound by construction or by
    /// the first successful [`Self::decrypt`] of a client request. Fails, without
    /// consuming a packet id, when a SIP022 server cipher has not learned one yet.
    /// Packet ids keep incrementing on the existing cipher; this never rebuilds
    /// the session key or restarts the counter.
    #[allow(clippy::too_many_arguments)]
    pub fn encrypt_response(
        &mut self,
        timestamp_secs: u64,
        host: &str,
        port: u16,
        padding: &[u8],
        payload: &[u8],
        salt: &[u8],
        nonce24: &[u8],
    ) -> Result<Vec<u8>, String> {
        if self.method.is_2022() && !self.client_session_locked {
            return Err(
                "client session id is not bound; decrypt a client request first".to_string(),
            );
        }
        let packet_id = self.server_packet_id;
        let next_packet_id = self
            .server_packet_id
            .checked_add(1)
            .ok_or_else(|| "server packet id exhausted".to_string())?;
        let packet = self.encrypt_packet(
            false,
            self.server_session_id,
            packet_id,
            timestamp_secs,
            host,
            port,
            padding,
            payload,
            salt,
            nonce24,
        )?;
        // Advance only after the body is sealed. A failed call must not skip a
        // packet id, and a successful one must never reuse this nonce.
        self.server_packet_id = next_packet_id;
        Ok(packet)
    }

    #[allow(clippy::too_many_arguments)]
    fn encrypt_packet(
        &mut self,
        from_client: bool,
        session_id: [u8; 8],
        packet_id: u64,
        timestamp_secs: u64,
        host: &str,
        port: u16,
        padding: &[u8],
        payload: &[u8],
        salt: &[u8],
        nonce24: &[u8],
    ) -> Result<Vec<u8>, String> {
        if padding.len() > MAX_PADDING_LEN {
            return Err(format!("padding exceeds {MAX_PADDING_LEN} bytes"));
        }
        let address = try_encode_target_address(host, port)?;
        match self.method.edition() {
            Edition::Sip004 => {
                if !padding.is_empty() {
                    return Err("SIP004 UDP has no padding".to_string());
                }
                self.encrypt_sip004(&address, payload, salt)
            }
            Edition::Sip022 => match self.method {
                Method::Chacha20Poly1305_2022 => self.encrypt_sip022_chacha(
                    from_client,
                    session_id,
                    packet_id,
                    timestamp_secs,
                    padding,
                    &address,
                    payload,
                    nonce24,
                ),
                Method::Aes128Gcm2022 | Method::Aes256Gcm2022 => self.encrypt_sip022_aes(
                    from_client,
                    session_id,
                    packet_id,
                    timestamp_secs,
                    padding,
                    &address,
                    payload,
                ),
                _ => Err("not a SIP022 method".to_string()),
            },
        }
    }

    fn encrypt_sip004(
        &mut self,
        address: &[u8],
        payload: &[u8],
        salt: &[u8],
    ) -> Result<Vec<u8>, String> {
        if salt.len() != self.method.salt_len() {
            return Err(format!(
                "salt must be {} bytes, got {}",
                self.method.salt_len(),
                salt.len()
            ));
        }
        let subkey = hkdf_sha1(&self.key, salt, SS2017_SUBKEY_INFO, self.method.key_len())?;
        let cipher = AeadCipher::new(self.method.aead_kind(), &subkey)?;
        self.scratch.clear();
        self.scratch
            .reserve(address.len() + payload.len() + TAG_LEN);
        self.scratch.extend_from_slice(address);
        self.scratch.extend_from_slice(payload);
        cipher.seal_in_place(&[0u8; XNONCE_LEN], &mut self.scratch)?;
        let mut out = Vec::with_capacity(salt.len() + self.scratch.len());
        out.extend_from_slice(salt);
        out.extend_from_slice(&self.scratch);
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn encrypt_sip022_aes(
        &mut self,
        from_client: bool,
        session_id: [u8; 8],
        packet_id: u64,
        timestamp_secs: u64,
        padding: &[u8],
        address: &[u8],
        payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        let mut header = [0u8; 16];
        header[..8].copy_from_slice(&session_id);
        header[8..].copy_from_slice(&packet_id.to_be_bytes());
        let nonce = {
            let mut n = [0u8; XNONCE_LEN];
            n[..NONCE_LEN].copy_from_slice(&header[4..16]);
            n
        };
        // Take the cached cipher out so sealing the scratch buffer does not
        // borrow `self` twice. Put it back before returning.
        self.ensure_aes_session(&session_id)?;
        let cipher = match self.aes_session.take() {
            Some((_, cipher)) => cipher,
            None => return Err("missing AES session cipher".to_string()),
        };
        self.scratch.clear();
        self.scratch
            .reserve(32 + padding.len() + address.len() + payload.len() + TAG_LEN);
        let client_session_id = self.client_session_id;
        write_sip022_udp_body(
            &mut self.scratch,
            from_client,
            timestamp_secs,
            &client_session_id,
            padding,
            address,
            payload,
        );
        let sealed = cipher.seal_in_place(&nonce, &mut self.scratch);
        self.aes_session = Some((session_id, cipher));
        sealed?;
        aes_ecb_encrypt(&self.key, &mut header)?;
        let mut out = Vec::with_capacity(16 + self.scratch.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&self.scratch);
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn encrypt_sip022_chacha(
        &mut self,
        from_client: bool,
        session_id: [u8; 8],
        packet_id: u64,
        timestamp_secs: u64,
        padding: &[u8],
        address: &[u8],
        payload: &[u8],
        nonce24: &[u8],
    ) -> Result<Vec<u8>, String> {
        if nonce24.len() != XNONCE_LEN {
            return Err(format!(
                "XChaCha nonce must be {XNONCE_LEN} bytes, got {}",
                nonce24.len()
            ));
        }
        let client_session_id = self.client_session_id;
        self.scratch.clear();
        self.scratch
            .reserve(48 + padding.len() + address.len() + payload.len() + TAG_LEN);
        self.scratch.extend_from_slice(&session_id);
        self.scratch.extend_from_slice(&packet_id.to_be_bytes());
        write_sip022_udp_body(
            &mut self.scratch,
            from_client,
            timestamp_secs,
            &client_session_id,
            padding,
            address,
            payload,
        );
        let cipher = self.chacha.as_ref().expect("chacha method");
        cipher
            .encrypt_in_place(GenericArray::from_slice(nonce24), b"", &mut self.scratch)
            .map_err(|_| "AEAD seal failed".to_string())?;
        let mut out = Vec::with_capacity(XNONCE_LEN + self.scratch.len());
        out.extend_from_slice(nonce24);
        out.extend_from_slice(&self.scratch);
        Ok(out)
    }

    fn ensure_aes_session(&mut self, session_id: &[u8; 8]) -> Result<(), String> {
        let reuse = matches!(self.aes_session.as_ref(), Some((id, _)) if id == session_id);
        if !reuse {
            let subkey = blake3_derive(self.method.key_len(), &self.key, session_id);
            let cipher = AeadCipher::new(self.method.aead_kind(), &subkey)?;
            self.aes_session = Some((*session_id, cipher));
        }
        Ok(())
    }

    /// Decrypts one datagram.
    ///
    /// `expect_client` selects the client→server layout (`true`) or server→client (`false`).
    /// `now_secs` checks the SIP022 timestamp window. SIP004 ignores the direction flag
    /// and the timestamp.
    pub fn decrypt(
        &mut self,
        packet: &[u8],
        expect_client: bool,
        now_secs: u64,
    ) -> Result<UdpMessage, String> {
        let message = match self.method.edition() {
            Edition::Sip004 => self.decrypt_sip004(packet)?,
            Edition::Sip022 => match self.method {
                Method::Chacha20Poly1305_2022 => {
                    self.decrypt_sip022_chacha(packet, expect_client, now_secs)?
                }
                Method::Aes128Gcm2022 | Method::Aes256Gcm2022 => {
                    self.decrypt_sip022_aes(packet, expect_client, now_secs)?
                }
                _ => return Err("not a SIP022 method".to_string()),
            },
        };
        if self.method.is_2022() && expect_client {
            self.observe_client_session(message.session_id)?;
            // A client request has no echoed client-session field. Report the
            // identity this cipher is now bound to.
            let mut message = message;
            message.client_session_id = self.client_session_id;
            return Ok(message);
        }
        if self.method.is_2022()
            && !expect_client
            && self.client_session_locked
            && message.client_session_id != self.client_session_id
        {
            return Err("response client session id does not match the bound session".to_string());
        }
        Ok(message)
    }

    /// Binds `session_id` from the first authenticated client request.
    ///
    /// Encryption of a request locks the constructor id first. A server cipher
    /// stays unlocked until this succeeds, then requires every later request to
    /// carry the learned id. Authentication failure never reaches here, so a bad
    /// packet cannot bind or replace the identity. Packet-id counters and the
    /// cached AES session cipher are left untouched.
    fn observe_client_session(&mut self, session_id: [u8; 8]) -> Result<(), String> {
        if self.client_session_locked {
            if session_id != self.client_session_id {
                return Err("client session id does not match the bound session".to_string());
            }
        } else {
            self.client_session_id = session_id;
            self.client_session_locked = true;
        }
        Ok(())
    }

    fn decrypt_sip004(&mut self, packet: &[u8]) -> Result<UdpMessage, String> {
        let salt_len = self.method.salt_len();
        if packet.len() < salt_len + TAG_LEN {
            return Err("UDP packet too short".to_string());
        }
        let (salt, body) = packet.split_at(salt_len);
        let subkey = hkdf_sha1(&self.key, salt, SS2017_SUBKEY_INFO, self.method.key_len())?;
        let cipher = AeadCipher::new(self.method.aead_kind(), &subkey)?;
        self.scratch.clear();
        self.scratch.extend_from_slice(body);
        cipher.open_in_place(&[0u8; XNONCE_LEN], &mut self.scratch)?;
        let (target, n) = decode_target_address(&self.scratch)?;
        let payload = self.scratch[n..].to_vec();
        Ok(UdpMessage {
            session_id: [0; 8],
            client_session_id: [0; 8],
            packet_id: 0,
            timestamp_secs: 0,
            padding: Vec::new(),
            target,
            payload,
        })
    }

    fn decrypt_sip022_aes(
        &mut self,
        packet: &[u8],
        expect_client: bool,
        now_secs: u64,
    ) -> Result<UdpMessage, String> {
        if packet.len() < 16 + TAG_LEN {
            return Err("UDP packet too short".to_string());
        }
        let mut header = [0u8; 16];
        header.copy_from_slice(&packet[..16]);
        aes_ecb_decrypt(&self.key, &mut header)?;
        let mut session_id = [0u8; 8];
        session_id.copy_from_slice(&header[..8]);
        let packet_id = u64::from_be_bytes(header[8..16].try_into().expect("8 bytes"));
        let mut nonce = [0u8; XNONCE_LEN];
        nonce[..NONCE_LEN].copy_from_slice(&header[4..16]);
        let subkey = blake3_udp_session_key(self.method.key_len(), &self.key, &session_id);
        let cipher = AeadCipher::new(self.method.aead_kind(), &subkey)?;
        self.scratch.clear();
        self.scratch.extend_from_slice(&packet[16..]);
        cipher.open_in_place(&nonce, &mut self.scratch)?;
        parse_sip022_udp_body(
            &self.scratch,
            expect_client,
            session_id,
            packet_id,
            now_secs,
        )
    }

    fn decrypt_sip022_chacha(
        &mut self,
        packet: &[u8],
        expect_client: bool,
        now_secs: u64,
    ) -> Result<UdpMessage, String> {
        if packet.len() < XNONCE_LEN + TAG_LEN {
            return Err("UDP packet too short".to_string());
        }
        let (nonce, body) = packet.split_at(XNONCE_LEN);
        let mut nonce_owned = [0u8; XNONCE_LEN];
        nonce_owned.copy_from_slice(nonce);
        self.scratch.clear();
        self.scratch.extend_from_slice(body);
        let cipher = self.chacha.as_ref().expect("chacha method");
        cipher
            .decrypt_in_place(
                GenericArray::from_slice(&nonce_owned),
                b"",
                &mut self.scratch,
            )
            .map_err(|_| "AEAD authentication failed".to_string())?;
        if self.scratch.len() < 16 {
            return Err("UDP body too short".to_string());
        }
        let mut session_id = [0u8; 8];
        session_id.copy_from_slice(&self.scratch[..8]);
        let packet_id = u64::from_be_bytes(self.scratch[8..16].try_into().expect("8 bytes"));
        parse_sip022_udp_body(
            &self.scratch[16..],
            expect_client,
            session_id,
            packet_id,
            now_secs,
        )
    }
}

fn write_sip022_udp_body(
    out: &mut Vec<u8>,
    from_client: bool,
    timestamp_secs: u64,
    client_session_id: &[u8; 8],
    padding: &[u8],
    address: &[u8],
    payload: &[u8],
) {
    out.push(if from_client {
        HEADER_TYPE_CLIENT_PACKET
    } else {
        HEADER_TYPE_SERVER_PACKET
    });
    out.extend_from_slice(&timestamp_secs.to_be_bytes());
    if !from_client {
        out.extend_from_slice(client_session_id);
    }
    let padding_len = u16::try_from(padding.len()).expect("padding cap fits u16");
    out.extend_from_slice(&padding_len.to_be_bytes());
    out.extend_from_slice(padding);
    out.extend_from_slice(address);
    out.extend_from_slice(payload);
}

fn parse_sip022_udp_body(
    body: &[u8],
    expect_client: bool,
    session_id: [u8; 8],
    packet_id: u64,
    now_secs: u64,
) -> Result<UdpMessage, String> {
    let min = if expect_client {
        1 + 8 + 2
    } else {
        1 + 8 + 8 + 2
    };
    if body.len() < min {
        return Err("UDP body too short".to_string());
    }
    let expect_type = if expect_client {
        HEADER_TYPE_CLIENT_PACKET
    } else {
        HEADER_TYPE_SERVER_PACKET
    };
    if body[0] != expect_type {
        return Err(format!("invalid UDP packet type {:#x}", body[0]));
    }
    let timestamp_secs = u64::from_be_bytes(body[1..9].try_into().expect("8 bytes"));
    if !timestamp_ok(timestamp_secs, now_secs) {
        return Err(format!(
            "packet timestamp {timestamp_secs} is outside allowed window"
        ));
    }
    let mut client_session_id = [0u8; 8];
    let rest = if expect_client {
        &body[9..]
    } else {
        client_session_id.copy_from_slice(&body[9..17]);
        &body[17..]
    };
    if rest.len() < 2 {
        return Err("missing UDP padding length".to_string());
    }
    let padding_len = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
    if padding_len > MAX_PADDING_LEN {
        return Err(format!("padding exceeds {MAX_PADDING_LEN} bytes"));
    }
    if rest.len() < 2 + padding_len {
        return Err("UDP padding extends beyond packet".to_string());
    }
    let padding = rest[2..2 + padding_len].to_vec();
    let (target, n) = decode_target_address(&rest[2 + padding_len..])?;
    let payload = rest[2 + padding_len + n..].to_vec();
    Ok(UdpMessage {
        session_id,
        client_session_id,
        packet_id,
        timestamp_secs,
        padding,
        target,
        payload,
    })
}

fn aes_ecb_encrypt(key: &[u8], block: &mut [u8; 16]) -> Result<(), String> {
    match key.len() {
        16 => {
            let cipher = <Aes128 as AesKeyInit>::new_from_slice(key)
                .map_err(|_| "invalid AES-128 key".to_string())?;
            cipher.encrypt_block(GenericArray::from_mut_slice(block));
            Ok(())
        }
        32 => {
            let cipher = <Aes256 as AesKeyInit>::new_from_slice(key)
                .map_err(|_| "invalid AES-256 key".to_string())?;
            cipher.encrypt_block(GenericArray::from_mut_slice(block));
            Ok(())
        }
        n => Err(format!("AES-ECB key must be 16 or 32 bytes, got {n}")),
    }
}

fn aes_ecb_decrypt(key: &[u8], block: &mut [u8; 16]) -> Result<(), String> {
    match key.len() {
        16 => {
            let cipher = <Aes128 as AesKeyInit>::new_from_slice(key)
                .map_err(|_| "invalid AES-128 key".to_string())?;
            cipher.decrypt_block(GenericArray::from_mut_slice(block));
            Ok(())
        }
        32 => {
            let cipher = <Aes256 as AesKeyInit>::new_from_slice(key)
                .map_err(|_| "invalid AES-256 key".to_string())?;
            cipher.decrypt_block(GenericArray::from_mut_slice(block));
            Ok(())
        }
        n => Err(format!("AES-ECB key must be 16 or 32 bytes, got {n}")),
    }
}

// ---------------------------------------------------------------------------
// MD5 (RFC 1321). Only used by EVP_BytesToKey; no md-5 crate is on the crate graph.
// ---------------------------------------------------------------------------

struct Md5 {
    state: [u32; 4],
    buffer: [u8; 64],
    buffer_len: usize,
    /// Message length in bytes. Padding converts this to a bit count.
    bytes: u64,
}

impl Md5 {
    fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            buffer: [0; 64],
            buffer_len: 0,
            bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.bytes = self.bytes.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            if data.len() < need {
                self.buffer[self.buffer_len..self.buffer_len + data.len()].copy_from_slice(data);
                self.buffer_len += data.len();
                return;
            }
            self.buffer[self.buffer_len..].copy_from_slice(&data[..need]);
            let block = self.buffer;
            self.transform(&block);
            self.buffer_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.transform(&block);
            data = &data[64..];
        }
        self.buffer[..data.len()].copy_from_slice(data);
        self.buffer_len = data.len();
    }

    fn finalize(mut self) -> [u8; 16] {
        let bits = self.bytes.wrapping_mul(8).to_le_bytes();
        let index = self.buffer_len;
        let pad_len = if index < 56 { 56 - index } else { 120 - index };
        let mut padding = [0u8; 64];
        padding[0] = 0x80;
        self.update(&padding[..pad_len]);
        self.update(&bits);
        let mut out = [0u8; 16];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn transform(&mut self, block: &[u8; 64]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
            5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76a_a478,
            0xe8c7_b756,
            0x2420_70db,
            0xc1bd_ceee,
            0xf57c_0faf,
            0x4787_c62a,
            0xa830_4613,
            0xfd46_9501,
            0x6980_98d8,
            0x8b44_f7af,
            0xffff_5bb1,
            0x895c_d7be,
            0x6b90_1122,
            0xfd98_7193,
            0xa679_438e,
            0x49b4_0821,
            0xf61e_2562,
            0xc040_b340,
            0x265e_5a51,
            0xe9b6_c7aa,
            0xd62f_105d,
            0x0244_1453,
            0xd8a1_e681,
            0xe7d3_fbc8,
            0x21e1_cde6,
            0xc337_07d6,
            0xf4d5_0d87,
            0x455a_14ed,
            0xa9e3_e905,
            0xfcef_a3f8,
            0x676f_02d9,
            0x8d2a_4c8a,
            0xfffa_3942,
            0x8771_f681,
            0x6d9d_6122,
            0xfde5_380c,
            0xa4be_ea44,
            0x4bde_cfa9,
            0xf6bb_4b60,
            0xbebf_bc70,
            0x289b_7ec6,
            0xeaa1_27fa,
            0xd4ef_3085,
            0x0488_1d05,
            0xd9d4_d039,
            0xe6db_99e5,
            0x1fa2_7cf8,
            0xc4ac_5665,
            0xf429_2244,
            0x432a_ff97,
            0xab94_23a7,
            0xfc93_a039,
            0x655b_59c3,
            0x8f0c_cc92,
            0xffef_f47d,
            0x8584_5dd1,
            0x6fa8_7e4f,
            0xfe2c_e6e0,
            0xa301_4314,
            0x4e08_11a1,
            0xf753_7e82,
            0xbd3a_f235,
            0x2ad7_d2bb,
            0xeb86_d391,
        ];
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let j = i * 4;
            *word = u32::from_le_bytes(block[j..j + 4].try_into().expect("md5 word"));
        }
        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PSK: [u8; 32] = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
        26, 27, 28, 29, 30, 31, 32,
    ];
    const SALT: [u8; 32] = [
        32, 31, 30, 29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16, 15, 14, 13, 12, 11, 10,
        9, 8, 7, 6, 5, 4, 3, 2, 1,
    ];

    fn material(method: Ss2022Method) -> (Vec<u8>, Vec<u8>) {
        let n = key_len(method);
        (PSK[..n].to_vec(), SALT[..n].to_vec())
    }

    #[test]
    fn blake3_session_key_matches_derive_key_for_32_bytes() {
        let mut joined = Vec::new();
        joined.extend_from_slice(&PSK);
        joined.extend_from_slice(&SALT);
        assert_eq!(
            session_key(&PSK, &SALT).as_slice(),
            blake3::derive_key(SESSION_SUBKEY_CONTEXT, &joined).as_slice()
        );
    }

    #[test]
    fn aes128_tcp_header_round_trip() {
        let method = Ss2022Method::Aes128Gcm;
        let (psk, salt) = material(method);
        let response_salt = vec![5u8; 16];
        let target = Ss2022TargetAddress {
            host: "example.com".to_string(),
            port: 443,
        };
        let mut enc = Ss2022Encoder::new(method, &psk, &salt).unwrap();
        let mut wire = enc
            .encode_client_request_header(1_000, &target, b"pad", b"first")
            .unwrap();
        assert_eq!(&wire[..16], salt.as_slice());
        wire.extend_from_slice(&enc.encode(b"next").unwrap());
        let (mut dec, header) =
            Ss2022Decoder::from_client_request(method, &psk, &wire, 1_000).unwrap();
        assert_eq!(header.initial_payload, b"first");
        assert_eq!(dec.decode(&[]).unwrap(), b"next");
        let mut enc = Ss2022Encoder::new(method, &psk, &response_salt).unwrap();
        let wire = enc
            .encode_server_response_header(2_000, &salt, b"reply")
            .unwrap();
        let (_dec, header) =
            Ss2022Decoder::from_server_response(method, &psk, &salt, &wire, 2_000).unwrap();
        assert_eq!(header.initial_payload, b"reply");
        assert_eq!(header.request_salt, salt);
    }

    fn runtime_methods() -> [Method; 6] {
        [
            Method::Aes128Gcm2017,
            Method::Aes256Gcm2017,
            Method::Chacha20Poly1305_2017,
            Method::Aes128Gcm2022,
            Method::Aes256Gcm2022,
            Method::Chacha20Poly1305_2022,
        ]
    }

    #[test]
    fn method_parse_and_key_lens() {
        for method in runtime_methods() {
            assert_eq!(Method::parse(method.as_str()).unwrap(), method);
            assert_eq!(method.salt_len(), method.key_len());
        }
        assert!(Method::parse("aes-192-gcm").is_err());
    }

    #[test]
    fn tcp_split_round_trip_all_methods() {
        for method in runtime_methods() {
            let n = method.key_len();
            let key = if method.is_2022() {
                vec![7u8; n]
            } else {
                evp_bytes_to_key(b"password", n)
            };
            let req_salt = vec![9u8; n];
            let resp_salt = vec![5u8; n];
            let mut client = TcpClientCodec::new(method, &key, &req_salt).unwrap();
            let mut server = TcpServerCodec::new(method, &key, &resp_salt, 1_000).unwrap();
            let padding: &[u8] = if method.is_2022() { b"pad" } else { b"" };
            let opening = client
                .open_request(1_000, "example.com", 443, padding, b"hello")
                .unwrap();
            let mut opened = None;
            for byte in &opening {
                if let Some(got) = server.push(&[*byte]).unwrap() {
                    assert!(opened.is_none());
                    opened = Some(got);
                }
            }
            let opened = opened.expect("server never opened");
            assert_eq!(opened.target.host, "example.com");
            assert_eq!(opened.target.port, 443);
            assert_eq!(opened.initial_payload, b"hello");
            if method.is_2022() {
                assert_eq!(opened.padding, b"pad");
                assert_eq!(opened.timestamp_secs, 1_000);
                assert_eq!(opened.request_salt, req_salt);
            }
            let more = client.encode(b"more-data").unwrap();
            let split = more.len() / 2;
            assert!(server.push(&more[..split]).unwrap().is_none());
            assert!(server.push(&more[split..]).unwrap().is_none());
            assert_eq!(server.decode().unwrap(), b"more-data");
            let reply = server.encode_response(1_000, b"reply").unwrap();
            let mut got = Vec::new();
            for byte in &reply {
                got.extend_from_slice(&client.decode(&[*byte]).unwrap());
            }
            got.extend_from_slice(&client.decode(&server.encode(b"rest").unwrap()).unwrap());
            assert_eq!(got, b"replyrest");
        }
    }

    #[test]
    fn tcp_tamper_and_bad_key_len() {
        for method in runtime_methods() {
            let n = method.key_len();
            let key = vec![4u8; n];
            let salt = vec![8u8; n];
            let mut client = TcpClientCodec::new(method, &key, &salt).unwrap();
            let padding: &[u8] = if method.is_2022() { b"p" } else { b"" };
            let mut wire = client
                .open_request(1_000, "a.com", 80, padding, b"x")
                .unwrap();
            wire[n + 3] ^= 0xff;
            let mut server = TcpServerCodec::new(method, &key, &vec![1u8; n], 1_000).unwrap();
            let mut failed = false;
            for byte in &wire {
                if server.push(&[*byte]).is_err() {
                    failed = true;
                    break;
                }
            }
            assert!(failed, "{method:?} accepted a tampered opening");
            assert!(server.push(&[0]).is_err());
            assert!(TcpClientCodec::new(method, &vec![0u8; n + 1], &salt).is_err());
            assert!(TcpServerCodec::new(method, &key, &vec![0u8; n.saturating_sub(1)], 1).is_err());
        }
    }

    #[test]
    fn tcp_overlong_chunk_is_rejected() {
        for (method, legacy) in [
            (Method::Aes128Gcm2017, Ss2017Method::Aes128Gcm),
            (Method::Aes256Gcm2017, Ss2017Method::Aes256Gcm),
            (
                Method::Chacha20Poly1305_2017,
                Ss2017Method::Chacha20Poly1305,
            ),
        ] {
            let n = method.key_len();
            let key = vec![3u8; n];
            let salt = vec![9u8; n];
            let sub = ss2017_session_key(legacy, &key, &salt).unwrap();
            let cipher = AeadCipher::new(method.aead_kind(), &sub).unwrap();
            let mut nonce = NonceCounter::new(NONCE_LEN);
            let mut wire = salt.clone();
            let mut body = 0x4000u16.to_be_bytes().to_vec();
            cipher
                .seal_in_place(&nonce.take_nonce().unwrap(), &mut body)
                .unwrap();
            wire.extend_from_slice(&body);
            let mut dec = Ss2017Decoder::new(legacy, &key).unwrap();
            assert!(dec.decode(legacy, &wire).is_err());
            assert!(dec.decode(legacy, &[]).is_err());
        }
    }

    #[test]
    fn udp_round_trip_and_bad_tag_all_methods() {
        let client_sid = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let server_sid = [8u8, 7, 6, 5, 4, 3, 2, 1];
        for method in runtime_methods() {
            let n = method.key_len();
            let key = vec![11u8; n];
            let mut a = UdpCipher::new(method, &key, client_sid, server_sid).unwrap();
            let mut b = UdpCipher::new(method, &key, client_sid, server_sid).unwrap();
            let salt = vec![2u8; n];
            let nonce = [9u8; 24];
            let padding: &[u8] = if method.is_2022() { b"zz" } else { b"" };
            let pkt = a
                .encrypt_request(5_000, "1.2.3.4", 53, padding, b"dns", &salt, &nonce)
                .unwrap();
            if matches!(method, Method::Aes128Gcm2022 | Method::Aes256Gcm2022) {
                assert_eq!(pkt.len(), 16 + (1 + 8 + 2 + padding.len() + 7 + 3) + 16);
            }
            if matches!(method, Method::Chacha20Poly1305_2022) {
                assert_eq!(&pkt[..24], &nonce);
            }
            if !method.is_2022() {
                assert_eq!(&pkt[..n], salt.as_slice());
            }
            let msg = b.decrypt(&pkt, true, 5_000).unwrap();
            assert_eq!(msg.payload, b"dns");
            assert_eq!(msg.target.port, 53);
            if method.is_2022() {
                assert_eq!(msg.session_id, client_sid);
                assert_eq!(msg.packet_id, 0);
                assert_eq!(msg.padding, b"zz");
            }
            let reply = a
                .encrypt_response(
                    5_000,
                    "1.2.3.4",
                    53,
                    padding,
                    b"ans",
                    &vec![6u8; n],
                    &[4u8; 24],
                )
                .unwrap();
            let back = b.decrypt(&reply, false, 5_000).unwrap();
            assert_eq!(back.payload, b"ans");
            if method.is_2022() {
                assert_eq!(back.session_id, server_sid);
                assert_eq!(back.client_session_id, client_sid);
            }
            let mut bad = pkt.clone();
            let last = bad.len() - 1;
            bad[last] ^= 0x5a;
            assert!(b.decrypt(&bad, true, 5_000).is_err());
        }
    }

    #[test]
    fn udp_packet_ids_increase_and_timestamp_is_checked() {
        let method = Method::Aes256Gcm2022;
        let mut c = UdpCipher::new(method, &[7u8; 32], [1u8; 8], [2u8; 8]).unwrap();
        let p0 = c.encrypt_request(100, "h", 1, b"", b"a", &[], &[]).unwrap();
        let p1 = c.encrypt_request(100, "h", 1, b"", b"b", &[], &[]).unwrap();
        assert_ne!(p0, p1);
        let mut d = UdpCipher::new(method, &[7u8; 32], [1u8; 8], [2u8; 8]).unwrap();
        assert_eq!(d.decrypt(&p0, true, 100).unwrap().packet_id, 0);
        assert_eq!(d.decrypt(&p1, true, 100).unwrap().packet_id, 1);
        assert!(d.decrypt(&p1, true, 140).is_err());
    }

    #[test]
    fn server_learns_client_session_and_rejects_a_change() {
        let learned = [9u8, 8, 7, 6, 5, 4, 3, 2];
        let other = [2u8, 3, 4, 5, 6, 7, 8, 9];
        let server_sid = [4u8; 8];
        // Placeholder stands in for the random id runtime generates before any
        // request has been decrypted.
        let placeholder = [0xA5u8; 8];
        for method in [
            Method::Aes128Gcm2022,
            Method::Aes256Gcm2022,
            Method::Chacha20Poly1305_2022,
        ] {
            let n = method.key_len();
            let key = vec![13u8; n];
            let mut client = UdpCipher::new(method, &key, learned, server_sid).unwrap();
            let mut server = UdpCipher::new(method, &key, placeholder, server_sid).unwrap();
            assert_eq!(server.client_session_id(), placeholder);
            let salt = vec![3u8; n];
            let nonce = [8u8; 24];
            assert!(
                server
                    .encrypt_response(5_000, "1.2.3.4", 53, b"", b"early", &salt, &nonce)
                    .is_err(),
                "{method:?} responded before learning a client session"
            );
            assert_eq!(server.server_packet_id(), 0);

            let first = client
                .encrypt_request(5_000, "1.2.3.4", 53, b"p", b"q", &salt, &nonce)
                .unwrap();
            let msg = server.decrypt(&first, true, 5_000).unwrap();
            assert_eq!(msg.session_id, learned);
            assert_eq!(msg.payload, b"q");
            assert_eq!(server.client_session_id(), learned);
            assert_eq!(server.server_packet_id(), 0);

            let mut stranger = UdpCipher::new(method, &key, other, server_sid).unwrap();
            let changed = stranger
                .encrypt_request(5_000, "1.2.3.4", 53, b"p", b"no", &salt, &[7u8; 24])
                .unwrap();
            assert!(
                server.decrypt(&changed, true, 5_000).is_err(),
                "{method:?} accepted a different client session id"
            );
            assert_eq!(server.client_session_id(), learned);
            assert_eq!(server.server_packet_id(), 0);

            let again = client
                .encrypt_request(5_000, "1.2.3.4", 53, b"p", b"ok", &salt, &[6u8; 24])
                .unwrap();
            assert_eq!(server.decrypt(&again, true, 5_000).unwrap().payload, b"ok");

            let reply_nonce = [5u8; 24];
            let reply = server
                .encrypt_response(5_000, "1.2.3.4", 53, b"p", b"ans", &salt, &reply_nonce)
                .unwrap();
            assert_eq!(server.server_packet_id(), 1);
            let back = client.decrypt(&reply, false, 5_000).unwrap();
            assert_eq!(back.payload, b"ans");
            assert_eq!(back.client_session_id, learned);
            assert_eq!(back.session_id, server_sid);
            assert_eq!(back.packet_id, 0);

            let second = server
                .encrypt_response(5_000, "1.2.3.4", 53, b"p", b"more", &salt, &[4u8; 24])
                .unwrap();
            assert_ne!(reply, second);
            assert_eq!(server.server_packet_id(), 2);
            let more = client.decrypt(&second, false, 5_000).unwrap();
            assert_eq!(more.payload, b"more");
            assert_eq!(more.packet_id, 1);
            assert_eq!(more.client_session_id, learned);

            let mut other_server = UdpCipher::new(method, &key, placeholder, server_sid).unwrap();
            assert_eq!(
                other_server
                    .decrypt(&changed, true, 5_000)
                    .unwrap()
                    .session_id,
                other
            );
            let foreign = other_server
                .encrypt_response(5_000, "1.2.3.4", 53, b"p", b"x", &salt, &[3u8; 24])
                .unwrap();
            assert!(
                client.decrypt(&foreign, false, 5_000).is_err(),
                "{method:?} accepted a response for a different client session"
            );
            assert_eq!(client.client_session_id(), learned);
        }
    }

    /// shadowsocks-crypto 0.8 derives the AES UDP session key from
    /// `psk || session_id.to_be_bytes()` (see `BytesMut::put_u64`). The same
    /// integer written little-endian must not open the packet.
    #[test]
    fn aes_udp_session_key_uses_big_endian_session_id() {
        let method = Method::Aes128Gcm2022;
        let key = [0x11u8; 16];
        let session_id = 0x0102_0304_0506_0708u64;
        let session = session_id.to_be_bytes();
        let official = blake3_udp_session_key(method.key_len(), &key, &session);
        let opposite = blake3_derive(method.key_len(), &key, &session_id.to_le_bytes());
        assert_ne!(
            official, opposite,
            "the big-endian integer encoding must differ from little-endian"
        );
        assert_eq!(official.len(), 16);

        let mut client = UdpCipher::new(method, &key, session, [9u8; 8]).unwrap();
        let packet = client
            .encrypt_request(1_700_000_000, "example.com", 443, b"", b"ping", &[], &[])
            .unwrap();
        let mut header = [0u8; 16];
        header.copy_from_slice(&packet[..16]);
        aes_ecb_decrypt(&key, &mut header).unwrap();
        assert_eq!(&header[..8], &session);
        let mut nonce = [0u8; XNONCE_LEN];
        nonce[..NONCE_LEN].copy_from_slice(&header[4..16]);

        let good = AeadCipher::new(method.aead_kind(), &official).unwrap();
        let mut body = packet[16..].to_vec();
        good.open_in_place(&nonce, &mut body).unwrap();
        assert!(body.ends_with(b"ping"));

        let wrong = AeadCipher::new(method.aead_kind(), &opposite).unwrap();
        let mut rejected = packet[16..].to_vec();
        assert!(wrong.open_in_place(&nonce, &mut rejected).is_err());
    }

    #[test]
    fn wrong_key_length_is_rejected() {
        assert!(Ss2022Encoder::new(Ss2022Method::Aes128Gcm, &[0u8; 32], &[0u8; 16]).is_err());
        assert!(Ss2022Encoder::new(Ss2022Method::Aes256Gcm, &[0u8; 16], &[0u8; 16]).is_err());
        assert!(ss2017_session_key(Ss2017Method::Aes128Gcm, &[0u8; 32], &[0u8; 16]).is_err());
        assert!(UdpCipher::new(Method::Aes128Gcm2017, &[0u8; 32], [0; 8], [0; 8]).is_err());
    }
}
