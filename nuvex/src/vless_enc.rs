//! Xray VLESS Encryption wire protocol.
//!
//! The byte layout follows Xray-core `proxy/vless/encryption` (common.go,
//! client.go, server.go, xor.go) and the request/response header layout in
//! `proxy/vless/encoding`. The encryption string grammar follows
//! `infra/conf/vless.go` `parseVLESSEncryption`.
//!
//! Only the ML-KEM-768 + X25519 scheme is implemented. A handshake never falls
//! back to an unencrypted path.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes::Aes256;
use aes_gcm::{AeadInPlace, Aes256Gcm, KeyInit, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chacha20poly1305::ChaCha20Poly1305;
use cipher::{KeyIvInit, StreamCipher};
use fips203::ml_kem_768::{self, CipherText, DecapsKey, EncapsKey, KG};
use fips203::traits::{Decaps, Encaps, KeyGen, SerDes};
use rand::{Rng, RngCore};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use x25519_dalek::{EphemeralSecret, PublicKey, StaticSecret};

const RECORD_TYPE: u8 = 23;
const RECORD_MAJOR: u8 = 3;
const RECORD_MINOR: u8 = 3;
const MAX_PLAINTEXT: usize = 8192;
const MIN_RECORD: usize = 17;
const MAX_RECORD: usize = 16_640;
const MLKEM_EK_LEN: usize = ml_kem_768::EK_LEN;
const MLKEM_CT_LEN: usize = ml_kem_768::CT_LEN;
const X25519_LEN: usize = 32;
const RELAY_HASH_LEN: usize = 32;

/// `mlkem768x25519plus.<appearance>.<seconds|rtt>[.<padding>...].<keys>`.
#[derive(Clone, Debug)]
pub struct EncryptionSpec {
    pub appearance: Appearance,
    pub seconds_from: u64,
    pub seconds_to: u64,
    pub rtt: RttMode,
    pub padding: Vec<[u32; 3]>,
    pub keys: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appearance {
    Native,
    XorPub,
    Random,
}

impl Appearance {
    fn xor_mode(self) -> u32 {
        match self {
            Self::Native => 0,
            Self::XorPub => 1,
            Self::Random => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RttMode {
    One,
    Zero,
}

#[derive(Debug, Error)]
pub enum EncError {
    #[error("invalid VLESS encryption parameter: {0}")]
    Parameter(String),
    #[error("VLESS encryption handshake failed: {0}")]
    Handshake(String),
    #[error("VLESS encryption record failed: {0}")]
    Record(String),
    #[error("io: {0}")]
    Io(#[from] io::Error),
}

pub type EncResult<T> = Result<T, EncError>;

pub fn parse_encryption(raw: &str, outbound: bool) -> EncResult<EncryptionSpec> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "none" {
        return Err(EncError::Parameter(
            "encryption must be mlkem768x25519plus, not none".into(),
        ));
    }
    let parts: Vec<&str> = raw.split('.').collect();
    if parts.len() < 4 || parts[0] != "mlkem768x25519plus" {
        return Err(EncError::Parameter(format!("unsupported scheme: {raw}")));
    }
    let appearance = match parts[1] {
        "native" => Appearance::Native,
        "xorpub" => Appearance::XorPub,
        "random" => Appearance::Random,
        other => {
            return Err(EncError::Parameter(format!(
                "unsupported appearance: {other}"
            )))
        }
    };
    let (seconds_from, seconds_to, rtt) = if outbound {
        match parts[2] {
            "1rtt" => (0, 0, RttMode::One),
            "0rtt" => (1, 0, RttMode::Zero),
            other => return Err(EncError::Parameter(format!("unsupported rtt: {other}"))),
        }
    } else {
        let body = parts[2].strip_suffix('s').unwrap_or(parts[2]);
        let mut split = body.splitn(2, '-');
        let from = split
            .next()
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| EncError::Parameter(format!("invalid ticket seconds: {}", parts[2])))?;
        let to = split
            .next()
            .map(|v| v.parse::<u64>())
            .transpose()
            .map_err(|_| EncError::Parameter(format!("invalid ticket seconds: {}", parts[2])))?;
        (from, to.unwrap_or(0), RttMode::One)
    };
    let expected_key_len = if outbound { MLKEM_EK_LEN } else { 64 };
    let mut padding_bytes = 0usize;
    for (index, segment) in parts[3..].iter().enumerate() {
        if segment.len() < 20 {
            padding_bytes += segment.len() + 1;
            continue;
        }
        let mut keys = Vec::new();
        for key in &parts[3 + index..] {
            let decoded = URL_SAFE_NO_PAD
                .decode(key)
                .map_err(|_| EncError::Parameter("invalid base64url key segment".into()))?;
            if decoded.len() != X25519_LEN && decoded.len() != expected_key_len {
                return Err(EncError::Parameter(format!(
                    "key segment has {} bytes, expected 32 or {expected_key_len}",
                    decoded.len()
                )));
            }
            keys.push(decoded);
        }
        let prefix_len = 27 + parts[2].len();
        let rest = raw.get(prefix_len..).ok_or_else(|| {
            EncError::Parameter("encryption string is shorter than its parsed prefix".into())
        })?;
        let padding = if padding_bytes == 0 {
            String::new()
        } else {
            rest.get(..padding_bytes - 1)
                .ok_or_else(|| EncError::Parameter("padding is truncated".into()))?
                .to_owned()
        };
        return Ok(EncryptionSpec {
            appearance,
            seconds_from,
            seconds_to,
            rtt,
            padding: parse_padding(&padding)?,
            keys,
        });
    }
    Err(EncError::Parameter("missing key segment".into()))
}

fn parse_padding(raw: &str) -> EncResult<Vec<[u32; 3]>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut blocks = Vec::new();
    let mut max_len = 0u64;
    for (index, block) in raw.split('.').enumerate() {
        let values: Vec<&str> = block.split('-').collect();
        if values.len() != 3 || values.iter().any(|v| v.is_empty()) {
            return Err(EncError::Parameter(format!(
                "invalid padding block: {block}"
            )));
        }
        let parsed = values
            .iter()
            .map(|v| v.parse::<u32>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| EncError::Parameter(format!("invalid padding number: {block}")))?;
        let item = [parsed[0], parsed[1], parsed[2]];
        if index == 0 && (item[0] < 100 || item[1] < 35 || item[2] < 35) {
            return Err(EncError::Parameter(
                "first padding length must be at least 100-35-35".into(),
            ));
        }
        if index % 2 == 0 {
            max_len += u64::from(item[1].max(item[2]));
        }
        blocks.push(item);
    }
    if max_len > 18 + 65_535 {
        return Err(EncError::Parameter(
            "total padding exceeds 65553 bytes".into(),
        ));
    }
    Ok(blocks)
}

fn create_padding(spec: &[[u32; 3]]) -> (Vec<usize>, Vec<Duration>) {
    let default = [[100, 111, 1111], [75, 0, 111], [50, 0, 3333]];
    let blocks = if spec.is_empty() { &default[..] } else { spec };
    let mut lengths = Vec::new();
    let mut gaps = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        let chosen = if block[0] >= rand::thread_rng().gen_range(0..=100) {
            rand::thread_rng().gen_range(block[1]..=block[2]) as usize
        } else {
            0
        };
        if index % 2 == 0 {
            lengths.push(chosen);
        } else {
            gaps.push(Duration::from_millis(chosen as u64));
        }
    }
    (lengths, gaps)
}

/// Reproduce `blake3.DeriveKey(string(context), key)` exactly, including a
/// binary context. The public Rust API only accepts UTF-8 contexts.
fn blake3_derive_key(context: &[u8], key_material: &[u8]) -> [u8; 32] {
    let words = crate::blake3_raw::derive_key(context, key_material);
    let mut output = [0u8; 32];
    for (index, word) in words.iter().enumerate() {
        output[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    output
}

#[allow(clippy::large_enum_variant)]
enum AeadKind {
    Aes(Aes256Gcm),
    ChaCha(ChaCha20Poly1305),
}

struct AeadState {
    kind: AeadKind,
    nonce: [u8; 12],
}

impl AeadState {
    fn new(context: &[u8], key_material: &[u8], aes: bool) -> Self {
        let key = blake3_derive_key(context, key_material);
        let kind = if aes {
            AeadKind::Aes(Aes256Gcm::new_from_slice(&key).expect("32-byte AES key"))
        } else {
            AeadKind::ChaCha(ChaCha20Poly1305::new_from_slice(&key).expect("32-byte ChaCha key"))
        };
        Self {
            kind,
            nonce: [0; 12],
        }
    }

    fn seal(&mut self, plaintext: &[u8], aad: &[u8]) -> Vec<u8> {
        let mut body = plaintext.to_vec();
        self.seal_in_place(&mut body, aad);
        body
    }

    fn seal_in_place(&mut self, body: &mut Vec<u8>, aad: &[u8]) {
        increase_nonce(&mut self.nonce);
        let tag = match &self.kind {
            AeadKind::Aes(aead) => aead
                .encrypt_in_place_detached(Nonce::from_slice(&self.nonce), aad, body)
                .expect("AES-GCM encryption"),
            AeadKind::ChaCha(aead) => aead
                .encrypt_in_place_detached(Nonce::from_slice(&self.nonce), aad, body)
                .expect("ChaCha20-Poly1305 encryption"),
        };
        body.extend_from_slice(tag.as_slice());
    }

    fn open(&mut self, ciphertext: &[u8], aad: &[u8]) -> EncResult<Vec<u8>> {
        if ciphertext.len() < 16 {
            return Err(EncError::Record("ciphertext shorter than its tag".into()));
        }
        let (body, tag) = ciphertext.split_at(ciphertext.len() - 16);
        let mut plain = body.to_vec();
        increase_nonce(&mut self.nonce);
        let result = match &self.kind {
            AeadKind::Aes(aead) => aead.decrypt_in_place_detached(
                Nonce::from_slice(&self.nonce),
                aad,
                &mut plain,
                tag.into(),
            ),
            AeadKind::ChaCha(aead) => aead.decrypt_in_place_detached(
                Nonce::from_slice(&self.nonce),
                aad,
                &mut plain,
                tag.into(),
            ),
        };
        result.map_err(|_| EncError::Record("AEAD authentication failed".into()))?;
        Ok(plain)
    }
}

fn increase_nonce(nonce: &mut [u8; 12]) {
    for index in 0..12 {
        let slot = &mut nonce[11 - index];
        *slot = slot.wrapping_add(1);
        if *slot != 0 {
            break;
        }
    }
}

fn encode_header(length: usize) -> [u8; 5] {
    let mut header = [RECORD_TYPE, RECORD_MAJOR, RECORD_MINOR, 0, 0];
    header[3] = (length >> 8) as u8;
    header[4] = length as u8;
    header
}

fn decode_header(header: &[u8]) -> EncResult<usize> {
    let length = (usize::from(header[3]) << 8) | usize::from(header[4]);
    if header[0] != RECORD_TYPE
        || header[1] != RECORD_MAJOR
        || header[2] != RECORD_MINOR
        || !(MIN_RECORD..=MAX_RECORD).contains(&length)
    {
        return Err(EncError::Record(format!("invalid header: {header:?}")));
    }
    Ok(length)
}

fn encode_length(length: usize) -> [u8; 2] {
    [(length >> 8) as u8, length as u8]
}

fn decode_length(bytes: &[u8]) -> usize {
    (usize::from(bytes[0]) << 8) | usize::from(bytes[1])
}

type Ctr = ctr::Ctr128BE<Aes256>;

fn new_ctr(key: &[u8], iv: &[u8]) -> Ctr {
    let derived = blake3_derive_key(b"VLESS", key);
    Ctr::new_from_slices(&derived, iv).expect("AES-256-CTR key and 16-byte IV")
}

struct XorState {
    outbound: Option<Ctr>,
    inbound: Option<Ctr>,
    out_skip: usize,
    in_skip: usize,
    out_header: Vec<u8>,
    in_header: Vec<u8>,
}

impl XorState {
    fn apply_outbound(&mut self, buffer: &mut [u8]) {
        let Some(cipher) = self.outbound.as_mut() else {
            return;
        };
        let mut rest = buffer;
        loop {
            if rest.len() <= self.out_skip {
                self.out_skip -= rest.len();
                return;
            }
            rest = &mut rest[self.out_skip..];
            self.out_skip = 0;
            let need = 5 - self.out_header.len();
            if rest.len() < need {
                self.out_header.extend_from_slice(rest);
                cipher.apply_keystream(rest);
                return;
            }
            let mut header = self.out_header.clone();
            header.extend_from_slice(&rest[..need]);
            self.out_skip = decode_header(&header).unwrap_or(0);
            self.out_header.clear();
            cipher.apply_keystream(&mut rest[..need]);
            rest = &mut rest[need..];
        }
    }

    fn apply_inbound(&mut self, buffer: &mut [u8]) {
        let Some(cipher) = self.inbound.as_mut() else {
            return;
        };
        let mut rest = buffer;
        loop {
            if rest.len() <= self.in_skip {
                self.in_skip -= rest.len();
                return;
            }
            rest = &mut rest[self.in_skip..];
            self.in_skip = 0;
            let need = 5 - self.in_header.len();
            if rest.len() < need {
                cipher.apply_keystream(rest);
                self.in_header.extend_from_slice(rest);
                return;
            }
            cipher.apply_keystream(&mut rest[..need]);
            let mut header = self.in_header.clone();
            header.extend_from_slice(&rest[..need]);
            self.in_skip = decode_header(&header).unwrap_or(0);
            self.in_header.clear();
            rest = &mut rest[need..];
        }
    }
}

#[derive(Clone)]
enum NfsClientKey {
    X25519(Vec<u8>),
    MlKem(Vec<u8>),
}

pub struct ClientInstance {
    keys: Vec<NfsClientKey>,
    key_bytes: Vec<Vec<u8>>,
    hashes: Vec<[u8; 32]>,
    relays_length: usize,
    xor_mode: u32,
    seconds: u32,
    padding: Vec<[u32; 3]>,
    ticket: Mutex<Option<ClientTicket>>,
}

struct ClientTicket {
    expires: Instant,
    pfs_key: Vec<u8>,
    ticket: Vec<u8>,
}

impl ClientInstance {
    pub fn new(spec: &EncryptionSpec) -> EncResult<Self> {
        if spec.keys.is_empty() {
            return Err(EncError::Parameter(
                "client encryption has no public key".into(),
            ));
        }
        let mut keys = Vec::new();
        let mut hashes = Vec::new();
        let mut relays_length = 0usize;
        for key in &spec.keys {
            match key.len() {
                X25519_LEN => {
                    relays_length += 64;
                    keys.push(NfsClientKey::X25519(key.clone()));
                }
                MLKEM_EK_LEN => {
                    relays_length += MLKEM_CT_LEN + RELAY_HASH_LEN;
                    keys.push(NfsClientKey::MlKem(key.clone()));
                }
                other => {
                    return Err(EncError::Parameter(format!(
                        "unexpected client key length {other}"
                    )))
                }
            }
            hashes.push(blake3::hash(key).into());
        }
        relays_length -= RELAY_HASH_LEN;
        Ok(Self {
            keys,
            key_bytes: spec.keys.clone(),
            hashes,
            relays_length,
            xor_mode: spec.appearance.xor_mode(),
            seconds: if spec.rtt == RttMode::Zero {
                spec.seconds_from as u32
            } else {
                0
            },
            padding: spec.padding.clone(),
            ticket: Mutex::new(None),
        })
    }

    pub async fn handshake<S>(&self, socket: &mut S) -> EncResult<Session>
    where
        S: AsyncReadExt + AsyncWriteExt + Unpin,
    {
        let use_aes = aes_hardware();
        let iv_and_relays = 16 + self.relays_length;
        let pfs_exchange_len = 18 + MLKEM_EK_LEN + X25519_LEN + 16;
        let (padding_lengths, padding_gaps) = create_padding(&self.padding);
        let padding_total: usize = padding_lengths.iter().sum();
        let mut hello = vec![0u8; iv_and_relays + pfs_exchange_len + padding_total];
        rand::thread_rng().fill_bytes(&mut hello[..16]);
        let iv = hello[..16].to_vec();

        let mut nfs_key = Vec::new();
        let mut last_ctr: Option<Ctr> = None;
        let mut relay_offset = 16usize;
        for (index, key) in self.keys.iter().enumerate() {
            let relay_len = match key {
                NfsClientKey::X25519(public) => {
                    let secret = EphemeralSecret::random_from_rng(rand::thread_rng());
                    let mine = PublicKey::from(&secret);
                    let mut public_bytes = *mine.as_bytes();
                    public_bytes[31] &= 0x7f;
                    hello[relay_offset..relay_offset + 32].copy_from_slice(&public_bytes);
                    let theirs = PublicKey::from(<[u8; 32]>::try_from(public.as_slice()).unwrap());
                    nfs_key = secret.diffie_hellman(&theirs).as_bytes().to_vec();
                    32
                }
                NfsClientKey::MlKem(public) => {
                    let encapsulation =
                        EncapsKey::try_from_bytes(public.as_slice().try_into().map_err(|_| {
                            EncError::Handshake(
                                "ML-KEM encapsulation key has the wrong length".into(),
                            )
                        })?)
                        .map_err(|e| {
                            EncError::Handshake(format!("invalid ML-KEM public key: {e}"))
                        })?;
                    let (shared, ciphertext) = encapsulation
                        .try_encaps_with_rng(&mut rand::thread_rng())
                        .map_err(|e| {
                            EncError::Handshake(format!("ML-KEM encapsulation failed: {e}"))
                        })?;
                    hello[relay_offset..relay_offset + MLKEM_CT_LEN]
                        .copy_from_slice(&ciphertext.into_bytes());
                    nfs_key = shared.into_bytes().to_vec();
                    MLKEM_CT_LEN
                }
            };
            if self.xor_mode > 0 {
                let mut ctr = new_ctr(&self.key_bytes[index], &iv);
                ctr.apply_keystream(&mut hello[relay_offset..relay_offset + relay_len]);
            }
            if let Some(previous) = last_ctr.as_mut() {
                previous.apply_keystream(&mut hello[relay_offset..relay_offset + 32]);
            }
            if index + 1 == self.keys.len() {
                break;
            }
            let mut next = new_ctr(&nfs_key, &iv);
            hello[relay_offset + relay_len..relay_offset + relay_len + 32]
                .copy_from_slice(&self.hashes[index + 1]);
            next.apply_keystream(
                &mut hello[relay_offset + relay_len..relay_offset + relay_len + 32],
            );
            last_ctr = Some(next);
            relay_offset += relay_len + 32;
        }

        let mut nfs_aead = AeadState::new(&iv, &nfs_key, use_aes);
        if self.seconds > 0 {
            let reusable = self.ticket.lock().unwrap().as_ref().and_then(|ticket| {
                (Instant::now() < ticket.expires)
                    .then(|| (ticket.pfs_key.clone(), ticket.ticket.clone()))
            });
            if let Some((pfs_key, ticket)) = reusable {
                let united = [pfs_key, nfs_key.clone()].concat();
                let length = nfs_aead.seal(&encode_length(32), &[]);
                hello[iv_and_relays..iv_and_relays + 18].copy_from_slice(&length);
                let sealed_ticket = nfs_aead.seal(&ticket, &[]);
                hello[iv_and_relays + 18..iv_and_relays + 50].copy_from_slice(&sealed_ticket);
                let prefix = hello[..iv_and_relays + 50].to_vec();
                let context = &prefix[iv_and_relays + 18..iv_and_relays + 50];
                let session = Session::new(
                    united,
                    context,
                    use_aes,
                    self.xor_mode == 2,
                    Some((iv, prefix.len())),
                );
                socket.write_all(&prefix).await?;
                return Ok(session);
            }
        }

        let decapsulation = KG::try_keygen_with_rng(&mut rand::thread_rng())
            .map_err(|e| EncError::Handshake(format!("ML-KEM key generation failed: {e}")))?;
        let x25519 = EphemeralSecret::random_from_rng(rand::thread_rng());
        let x25519_public = PublicKey::from(&x25519);
        let mut pfs_public = decapsulation.0.clone().into_bytes().to_vec();
        pfs_public.extend_from_slice(x25519_public.as_bytes());
        let length = nfs_aead.seal(&encode_length(pfs_exchange_len - 18), &[]);
        hello[iv_and_relays..iv_and_relays + 18].copy_from_slice(&length);
        let sealed_public = nfs_aead.seal(&pfs_public, &[]);
        hello[iv_and_relays + 18..iv_and_relays + pfs_exchange_len].copy_from_slice(&sealed_public);
        let padding_start = iv_and_relays + pfs_exchange_len;
        let padding_length_field =
            nfs_aead.seal(&encode_length(padding_total.saturating_sub(18)), &[]);
        hello[padding_start..padding_start + 18].copy_from_slice(&padding_length_field);
        let filler_end = padding_start + padding_total - 16;
        let sealed_padding = nfs_aead.seal(&hello[padding_start + 18..filler_end], &[]);
        hello[padding_start + 18..].copy_from_slice(&sealed_padding);

        let mut first = padding_lengths.first().copied().unwrap_or(0);
        first += iv_and_relays + pfs_exchange_len;
        let mut sent = 0usize;
        for (index, length) in std::iter::once(first)
            .chain(padding_lengths.into_iter().skip(1))
            .enumerate()
        {
            if length > 0 {
                socket.write_all(&hello[sent..sent + length]).await?;
                sent += length;
            }
            if let Some(gap) = padding_gaps.get(index) {
                tokio::time::sleep(*gap).await;
            }
        }

        let mut encrypted_peer = vec![0u8; MLKEM_CT_LEN + X25519_LEN + 16];
        socket.read_exact(&mut encrypted_peer).await?;
        let mut reply_aead = AeadState::new(&iv, &nfs_key, use_aes);
        // The server seals this reply with MaxNonce, so replay that nonce.
        reply_aead.nonce = [255; 12];
        let peer_public = reply_aead.open(&encrypted_peer, &[])?;
        let ciphertext =
            CipherText::try_from_bytes(peer_public[..MLKEM_CT_LEN].try_into().unwrap())
                .map_err(|e| EncError::Handshake(format!("invalid ML-KEM ciphertext: {e}")))?;
        let mlkem_shared = decapsulation
            .1
            .try_decaps(&ciphertext)
            .map_err(|e| EncError::Handshake(format!("ML-KEM decapsulation failed: {e}")))?
            .into_bytes();
        let peer_x = PublicKey::from(
            <[u8; 32]>::try_from(&peer_public[MLKEM_CT_LEN..MLKEM_CT_LEN + 32]).map_err(|_| {
                EncError::Handshake("server X25519 key has the wrong length".into())
            })?,
        );
        let x_shared = x25519.diffie_hellman(&peer_x);
        let mut pfs_key = mlkem_shared.to_vec();
        pfs_key.extend_from_slice(x_shared.as_bytes());
        let united = [pfs_key.clone(), nfs_key].concat();
        let mut peer_aead =
            AeadState::new(&peer_public[..MLKEM_CT_LEN + X25519_LEN], &united, use_aes);

        let mut encrypted_ticket = [0u8; 32];
        socket.read_exact(&mut encrypted_ticket).await?;
        let ticket = peer_aead.open(&encrypted_ticket, &[])?;
        let seconds = decode_length(&ticket);
        if self.seconds > 0 && seconds > 0 {
            *self.ticket.lock().unwrap() = Some(ClientTicket {
                expires: Instant::now() + Duration::from_secs(seconds as u64),
                pfs_key,
                ticket: ticket[..16].to_vec(),
            });
        }
        let mut encrypted_length = [0u8; 18];
        socket.read_exact(&mut encrypted_length).await?;
        let length_plain = peer_aead.open(&encrypted_length, &[])?;
        let peer_padding = decode_length(&length_plain);
        let mut padding = vec![0u8; peer_padding];
        socket.read_exact(&mut padding).await?;
        peer_aead.open(&padding, &[])?;

        let mut session = Session::new(united.clone(), &pfs_public, use_aes, false, None);
        session.peer = Some(AeadState::new(
            &peer_public[..MLKEM_CT_LEN + X25519_LEN],
            &united,
            use_aes,
        ));
        // The ticket and padding length consumed two peer nonces above.
        if let Some(peer) = session.peer.as_mut() {
            peer.nonce = peer_aead.nonce;
        }
        if self.xor_mode == 2 {
            session.xor = Some(XorState {
                outbound: Some(new_ctr(&united, &iv)),
                inbound: Some(new_ctr(&united, &ticket[..16])),
                out_skip: 0,
                in_skip: 0,
                out_header: Vec::with_capacity(5),
                in_header: Vec::with_capacity(5),
            });
        }
        Ok(session)
    }
}

struct ServerSession {
    pfs_key: Vec<u8>,
    nfs_keys: Mutex<Vec<[u8; 32]>>,
}

pub struct ServerInstance {
    keys: Vec<ServerKey>,
    public_keys: Vec<Vec<u8>>,
    hashes: Vec<[u8; 32]>,
    relays_length: usize,
    xor_mode: u32,
    seconds_from: u64,
    seconds_to: u64,
    padding: Vec<[u32; 3]>,
    tickets: RwLock<Vec<StoredTicket>>,
}

enum ServerKey {
    X25519([u8; 32]),
    MlKem(Vec<u8>),
}
struct StoredTicket {
    ticket: [u8; 16],
    expires_minute: i64,
    session: ServerSession,
}

impl ServerInstance {
    pub fn new(spec: &EncryptionSpec) -> EncResult<Self> {
        if spec.keys.is_empty() {
            return Err(EncError::Parameter(
                "server decryption has no private key".into(),
            ));
        }
        let mut keys = Vec::new();
        let mut public_keys = Vec::new();
        let mut hashes = Vec::new();
        let mut relays_length = 0usize;
        for raw in &spec.keys {
            match raw.len() {
                X25519_LEN => {
                    let raw_secret = <[u8; 32]>::try_from(raw.as_slice()).unwrap();
                    let public = PublicKey::from(&StaticSecret::from(raw_secret))
                        .as_bytes()
                        .to_vec();
                    relays_length += 64;
                    hashes.push(blake3::hash(&public).into());
                    public_keys.push(public);
                    keys.push(ServerKey::X25519(raw_secret));
                }
                64 => {
                    let seed: [u8; 64] = raw.as_slice().try_into().unwrap();
                    let (d, z) = seed.split_at(32);
                    let (encapsulation, decapsulation) =
                        KG::keygen_from_seed(d.try_into().unwrap(), z.try_into().unwrap());
                    let public = encapsulation.into_bytes().to_vec();
                    relays_length += MLKEM_CT_LEN + RELAY_HASH_LEN;
                    hashes.push(blake3::hash(&public).into());
                    public_keys.push(public);
                    keys.push(ServerKey::MlKem(decapsulation.into_bytes().to_vec()));
                }
                other => {
                    return Err(EncError::Parameter(format!(
                        "unexpected server key length {other}"
                    )))
                }
            }
        }
        relays_length -= RELAY_HASH_LEN;
        Ok(Self {
            keys,
            public_keys,
            hashes,
            relays_length,
            xor_mode: spec.appearance.xor_mode(),
            seconds_from: spec.seconds_from,
            seconds_to: spec.seconds_to,
            padding: spec.padding.clone(),
            tickets: RwLock::new(Vec::new()),
        })
    }

    pub async fn handshake<S>(&self, socket: &mut S) -> EncResult<Session>
    where
        S: AsyncReadExt + AsyncWriteExt + Unpin,
    {
        let mut iv_and_relays = vec![0u8; 16 + self.relays_length];
        socket.read_exact(&mut iv_and_relays).await?;
        let iv = iv_and_relays[..16].to_vec();
        let mut relays = iv_and_relays[16..].to_vec();
        let mut nfs_key = Vec::new();
        let mut last_ctr: Option<Ctr> = None;
        for (index, key) in self.keys.iter().enumerate() {
            if let Some(previous) = last_ctr.as_mut() {
                previous.apply_keystream(&mut relays[..32]);
            }
            let relay_len = match key {
                ServerKey::MlKem(_) => MLKEM_CT_LEN,
                ServerKey::X25519(_) => X25519_LEN,
            };
            if self.xor_mode > 0 {
                let mut ctr = new_ctr(&self.public_keys[index], &iv);
                ctr.apply_keystream(&mut relays[..relay_len]);
            }
            match key {
                ServerKey::X25519(secret) => {
                    let raw = <[u8; 32]>::try_from(&relays[..32])
                        .map_err(|_| EncError::Handshake("truncated X25519 relay".into()))?;
                    if raw[31] > 127 {
                        return Err(EncError::Handshake(
                            "peer X25519 public key has its high bit set".into(),
                        ));
                    }
                    let secret = StaticSecret::from(*secret);
                    nfs_key = secret
                        .diffie_hellman(&PublicKey::from(raw))
                        .as_bytes()
                        .to_vec();
                }
                ServerKey::MlKem(secret) => {
                    let secret = DecapsKey::try_from_bytes(secret.as_slice().try_into().unwrap())
                        .map_err(|error| {
                        EncError::Handshake(format!("invalid stored ML-KEM key: {error}"))
                    })?;
                    let ciphertext =
                        CipherText::try_from_bytes(relays[..MLKEM_CT_LEN].try_into().unwrap())
                            .map_err(|error| {
                                EncError::Handshake(format!("invalid ML-KEM relay: {error}"))
                            })?;
                    nfs_key = secret
                        .try_decaps(&ciphertext)
                        .map_err(|error| {
                            EncError::Handshake(format!("ML-KEM decapsulation failed: {error}"))
                        })?
                        .into_bytes()
                        .to_vec();
                }
            }
            if index + 1 == self.keys.len() {
                break;
            }
            relays = relays[relay_len..].to_vec();
            let mut ctr = new_ctr(&nfs_key, &iv);
            ctr.apply_keystream(&mut relays[..32]);
            if relays[..32] != self.hashes[index + 1] {
                return Err(EncError::Handshake(
                    "relay authentication hash mismatch".into(),
                ));
            }
            last_ctr = Some(ctr);
            relays = relays[32..].to_vec();
        }

        let mut nfs_aead = AeadState::new(&iv, &nfs_key, true);
        let mut encrypted_length = [0u8; 18];
        socket.read_exact(&mut encrypted_length).await?;
        let length_plain = match nfs_aead.open(&encrypted_length, &[]) {
            Ok(value) => value,
            Err(_) => {
                nfs_aead = AeadState::new(&iv, &nfs_key, false);
                nfs_aead.open(&encrypted_length, &[])?
            }
        };
        let use_aes = matches!(nfs_aead.kind, AeadKind::Aes(_));
        let length = decode_length(&length_plain);
        if length == 32 {
            return self
                .accept_zero_rtt(socket, &iv, &nfs_key, &mut nfs_aead, use_aes)
                .await;
        }
        if length < MLKEM_EK_LEN + X25519_LEN + 16 {
            return Err(EncError::Handshake("PFS public key is too short".into()));
        }
        let mut encrypted_public = vec![0u8; length];
        socket.read_exact(&mut encrypted_public).await?;
        let client_public = nfs_aead.open(&encrypted_public, &[])?;
        let encapsulation = EncapsKey::try_from_bytes(
            client_public[..MLKEM_EK_LEN].try_into().unwrap(),
        )
        .map_err(|error| EncError::Handshake(format!("invalid client ML-KEM key: {error}")))?;
        let (mlkem_shared, ciphertext) = encapsulation
            .try_encaps_with_rng(&mut rand::thread_rng())
            .map_err(|error| {
                EncError::Handshake(format!("ML-KEM encapsulation failed: {error}"))
            })?;
        let peer_x = PublicKey::from(
            <[u8; 32]>::try_from(&client_public[MLKEM_EK_LEN..MLKEM_EK_LEN + 32]).map_err(
                |_| EncError::Handshake("client X25519 key has the wrong length".into()),
            )?,
        );
        let x_secret = EphemeralSecret::random_from_rng(rand::thread_rng());
        let x_public = PublicKey::from(&x_secret);
        let x_shared = x_secret.diffie_hellman(&peer_x);
        let mut pfs_key = mlkem_shared.into_bytes().to_vec();
        pfs_key.extend_from_slice(x_shared.as_bytes());
        let mut pfs_public = ciphertext.into_bytes().to_vec();
        pfs_public.extend_from_slice(x_public.as_bytes());
        let united = [pfs_key.clone(), nfs_key].concat();

        let mut ticket = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut ticket);
        let seconds = if self.seconds_to == 0 {
            self.seconds_from * rand::thread_rng().gen_range(50..=100) / 100
        } else {
            rand::thread_rng().gen_range(self.seconds_from..=self.seconds_to)
        };
        ticket[..2].copy_from_slice(&encode_length(seconds as usize));
        if seconds > 0 {
            let minute = (now_unix() + self.seconds_from.max(self.seconds_to) as i64) / 60 + 2;
            self.tickets.write().unwrap().push(StoredTicket {
                ticket,
                expires_minute: minute,
                session: ServerSession {
                    pfs_key,
                    nfs_keys: Mutex::new(Vec::new()),
                },
            });
        }

        let (padding_lengths, padding_gaps) = create_padding(&self.padding);
        let padding_total: usize = padding_lengths.iter().sum();
        let exchange_len = MLKEM_CT_LEN + X25519_LEN + 16;
        let mut hello = vec![0u8; exchange_len + 32 + padding_total];
        let mut reply_aead = AeadState::new(&iv, &united[64..], use_aes);
        reply_aead.nonce = [255; 12];
        hello[..exchange_len].copy_from_slice(&reply_aead.seal(&pfs_public, &[]));
        let mut local_aead = AeadState::new(&pfs_public, &united, use_aes);
        hello[exchange_len..exchange_len + 32].copy_from_slice(&local_aead.seal(&ticket, &[]));
        let padding_start = exchange_len + 32;
        hello[padding_start..padding_start + 18].copy_from_slice(
            &local_aead.seal(&encode_length(padding_total.saturating_sub(18)), &[]),
        );
        let filler_end = padding_start + padding_total - 16;
        let sealed_padding = local_aead.seal(&hello[padding_start + 18..filler_end], &[]);
        hello[padding_start + 18..].copy_from_slice(&sealed_padding);

        let mut sent = 0usize;
        let first = exchange_len + 32 + padding_lengths.first().copied().unwrap_or(0);
        for (index, piece) in std::iter::once(first)
            .chain(padding_lengths.into_iter().skip(1))
            .enumerate()
        {
            if piece > 0 {
                socket.write_all(&hello[sent..sent + piece]).await?;
                sent += piece;
            }
            if let Some(gap) = padding_gaps.get(index) {
                tokio::time::sleep(*gap).await;
            }
        }
        let mut client_padding_length = [0u8; 18];
        socket.read_exact(&mut client_padding_length).await?;
        let plain_length = nfs_aead.open(&client_padding_length, &[])?;
        let mut client_padding = vec![0u8; decode_length(&plain_length)];
        socket.read_exact(&mut client_padding).await?;
        nfs_aead.open(&client_padding, &[])?;

        let mut session = Session::new(united.clone(), &pfs_public, use_aes, false, None);
        session.local = local_aead;
        session.peer = Some(AeadState::new(
            &client_public[..MLKEM_EK_LEN + X25519_LEN],
            &united,
            use_aes,
        ));
        if self.xor_mode == 2 {
            session.xor = Some(XorState {
                outbound: Some(new_ctr(&united, &ticket)),
                inbound: Some(new_ctr(&united, &iv)),
                out_skip: 0,
                in_skip: 0,
                out_header: Vec::with_capacity(5),
                in_header: Vec::with_capacity(5),
            });
        }
        Ok(session)
    }

    async fn accept_zero_rtt<S>(
        &self,
        socket: &mut S,
        iv: &[u8],
        nfs_key: &[u8],
        nfs_aead: &mut AeadState,
        use_aes: bool,
    ) -> EncResult<Session>
    where
        S: AsyncReadExt + AsyncWriteExt + Unpin,
    {
        if self.seconds_from == 0 && self.seconds_to == 0 {
            return Err(EncError::Handshake("0-RTT is disabled".into()));
        }
        let mut encrypted_ticket = [0u8; 32];
        socket.read_exact(&mut encrypted_ticket).await?;
        let ticket = nfs_aead.open(&encrypted_ticket, &[])?;
        let ticket_id = <[u8; 16]>::try_from(ticket.as_slice())
            .map_err(|_| EncError::Handshake("ticket has the wrong length".into()))?;
        let ticket_state = {
            let mut store = self.tickets.write().unwrap();
            let now = now_unix() / 60;
            store.retain(|item| item.expires_minute >= now);
            let position = store.iter().position(|item| item.ticket == ticket_id);
            if let Some(position) = position {
                let found = &store[position];
                let mut seen = found.session.nfs_keys.lock().unwrap();
                let fingerprint: [u8; 32] = blake3::hash(nfs_key).into();
                if seen.contains(&fingerprint) {
                    Some(Err(()))
                } else {
                    seen.push(fingerprint);
                    Some(Ok(found.session.pfs_key.clone()))
                }
            } else {
                None
            }
        };
        let pfs_key = match ticket_state {
            None => {
                let mut noise = vec![0u8; rand::thread_rng().gen_range(1279..=2279)];
                loop {
                    rand::thread_rng().fill_bytes(&mut noise);
                    if decode_header(&noise).is_err() {
                        break;
                    }
                }
                socket.write_all(&noise).await?;
                return Err(EncError::Handshake("expired 0-RTT ticket".into()));
            }
            Some(Err(())) => return Err(EncError::Handshake("0-RTT replay detected".into())),
            Some(Ok(key)) => key,
        };
        let united = [pfs_key, nfs_key.to_vec()].concat();
        let mut prefix = vec![0u8; 16];
        rand::thread_rng().fill_bytes(&mut prefix);
        let mut session = Session::new(
            united.clone(),
            &prefix,
            use_aes,
            false,
            Some((iv.to_vec(), 16)),
        );
        session.peer = Some(AeadState::new(&encrypted_ticket, &united, use_aes));
        socket.write_all(&prefix).await?;
        Ok(session)
    }
}

pub struct Session {
    united: Vec<u8>,
    local: AeadState,
    peer: Option<AeadState>,
    use_aes: bool,
    xor: Option<XorState>,
    pending: Vec<u8>,
    record_reader: RecordReader,
}

impl Session {
    fn new(
        united: Vec<u8>,
        context: &[u8],
        use_aes: bool,
        random_xor: bool,
        pending: Option<(Vec<u8>, usize)>,
    ) -> Self {
        let xor = pending.map(|(iv, skip)| XorState {
            outbound: random_xor.then(|| new_ctr(&united, &iv)),
            inbound: None,
            out_skip: skip,
            in_skip: 0,
            out_header: Vec::with_capacity(5),
            in_header: Vec::with_capacity(5),
        });
        Self {
            local: AeadState::new(context, &united, use_aes),
            united,
            peer: None,
            use_aes,
            xor,
            pending: Vec::new(),
            record_reader: RecordReader::new(),
        }
    }

    pub async fn write_record<S>(&mut self, socket: &mut S, plaintext: &[u8]) -> EncResult<()>
    where
        S: AsyncWriteExt + Unpin,
    {
        if plaintext.is_empty() {
            return Ok(());
        }
        for chunk in plaintext.chunks(MAX_PLAINTEXT) {
            let mut record = encode_header(chunk.len() + 16).to_vec();
            let mut body = chunk.to_vec();
            self.local.seal_in_place(&mut body, &record);
            record.extend_from_slice(&body);
            if let Some(xor) = self.xor.as_mut() {
                xor.apply_outbound(&mut record);
            }
            socket.write_all(&record).await?;
        }
        Ok(())
    }

    pub async fn read_some<S>(&mut self, socket: &mut S, output: &mut [u8]) -> EncResult<usize>
    where
        S: AsyncReadExt + Unpin,
    {
        if self.pending.is_empty() {
            self.pending = self.read_record(socket).await?;
        }
        let size = self.pending.len().min(output.len());
        output[..size].copy_from_slice(&self.pending[..size]);
        self.pending.drain(..size);
        Ok(size)
    }

    pub async fn read_record<S>(&mut self, socket: &mut S) -> EncResult<Vec<u8>>
    where
        S: AsyncReadExt + Unpin,
    {
        self.record_reader
            .read_state(
                socket,
                &mut self.peer,
                &self.united,
                self.use_aes,
                self.xor.as_mut().map(|xor| xor as &mut dyn InboundXor),
            )
            .await
    }

    pub async fn read_record_with<S>(
        &mut self,
        socket: &mut S,
        reader: &mut RecordReader,
    ) -> EncResult<Vec<u8>>
    where
        S: AsyncReadExt + Unpin,
    {
        reader
            .read_state(
                socket,
                &mut self.peer,
                &self.united,
                self.use_aes,
                self.xor.as_mut().map(|xor| xor as &mut dyn InboundXor),
            )
            .await
    }

    /// Split the two AEAD directions so one task can read while another writes.
    /// Inbound XOR state stays with the reader; outbound XOR state stays with
    /// the writer. Neither half shares the nonce counter of the other. The
    /// reader derives the peer key from the next 16 bytes when it is not yet
    /// installed, using the same united key as [`Self::read_record`].
    pub fn into_split(self) -> (SessionReader, SessionWriter) {
        let (out_xor, in_xor) = match self.xor {
            Some(xor) => (
                Some(DirectionXor {
                    cipher: xor.outbound,
                    skip: xor.out_skip,
                    header: xor.out_header,
                }),
                Some(DirectionXor {
                    cipher: xor.inbound,
                    skip: xor.in_skip,
                    header: xor.in_header,
                }),
            ),
            None => (None, None),
        };
        (
            SessionReader {
                united: self.united.clone(),
                peer: self.peer,
                use_aes: self.use_aes,
                xor: in_xor,
                pending: self.pending,
                record_reader: self.record_reader,
            },
            SessionWriter {
                local: self.local,
                xor: out_xor,
            },
        )
    }
}

struct DirectionXor {
    cipher: Option<Ctr>,
    skip: usize,
    header: Vec<u8>,
}

impl DirectionXor {
    fn apply(&mut self, buffer: &mut [u8], inbound: bool) {
        let Some(cipher) = self.cipher.as_mut() else {
            return;
        };
        let mut rest = buffer;
        loop {
            if rest.len() <= self.skip {
                self.skip -= rest.len();
                return;
            }
            rest = &mut rest[self.skip..];
            self.skip = 0;
            let need = 5 - self.header.len();
            if rest.len() < need {
                if inbound {
                    cipher.apply_keystream(rest);
                    self.header.extend_from_slice(rest);
                } else {
                    self.header.extend_from_slice(rest);
                    cipher.apply_keystream(rest);
                }
                return;
            }
            if inbound {
                cipher.apply_keystream(&mut rest[..need]);
                let mut header = self.header.clone();
                header.extend_from_slice(&rest[..need]);
                self.skip = decode_header(&header).unwrap_or(0);
            } else {
                let mut header = self.header.clone();
                header.extend_from_slice(&rest[..need]);
                self.skip = decode_header(&header).unwrap_or(0);
                cipher.apply_keystream(&mut rest[..need]);
            }
            self.header.clear();
            rest = &mut rest[need..];
        }
    }
}

/// Inbound half of a [`Session`]. It owns the peer AEAD and inbound XOR state.
pub struct SessionReader {
    united: Vec<u8>,
    peer: Option<AeadState>,
    use_aes: bool,
    xor: Option<DirectionXor>,
    pending: Vec<u8>,
    record_reader: RecordReader,
}

impl SessionReader {
    pub async fn read_record<S>(&mut self, socket: &mut S) -> EncResult<Vec<u8>>
    where
        S: AsyncReadExt + Unpin,
    {
        self.record_reader
            .read_state(
                socket,
                &mut self.peer,
                &self.united,
                self.use_aes,
                self.xor.as_mut().map(|xor| xor as &mut dyn InboundXor),
            )
            .await
    }

    pub async fn read_record_with<S>(
        &mut self,
        socket: &mut S,
        reader: &mut RecordReader,
    ) -> EncResult<Vec<u8>>
    where
        S: AsyncReadExt + Unpin,
    {
        reader
            .read_state(
                socket,
                &mut self.peer,
                &self.united,
                self.use_aes,
                self.xor.as_mut().map(|xor| xor as &mut dyn InboundXor),
            )
            .await
    }

    pub async fn read_some<S>(&mut self, socket: &mut S, output: &mut [u8]) -> EncResult<usize>
    where
        S: AsyncReadExt + Unpin,
    {
        if self.pending.is_empty() {
            self.pending = self.read_record(socket).await?;
        }
        let size = self.pending.len().min(output.len());
        output[..size].copy_from_slice(&self.pending[..size]);
        self.pending.drain(..size);
        Ok(size)
    }
}

/// Outbound half of a [`Session`]. It owns the local AEAD and outbound XOR state.
pub struct SessionWriter {
    local: AeadState,
    xor: Option<DirectionXor>,
}

impl SessionWriter {
    pub async fn write_record<S>(&mut self, socket: &mut S, plaintext: &[u8]) -> EncResult<()>
    where
        S: AsyncWriteExt + Unpin,
    {
        if plaintext.is_empty() {
            return Ok(());
        }
        for chunk in plaintext.chunks(MAX_PLAINTEXT) {
            let mut record = encode_header(chunk.len() + 16).to_vec();
            let mut body = chunk.to_vec();
            self.local.seal_in_place(&mut body, &record);
            record.extend_from_slice(&body);
            if let Some(xor) = self.xor.as_mut() {
                xor.apply(&mut record, false);
            }
            socket.write_all(&record).await?;
        }
        Ok(())
    }
}

/// Bytes of one inbound record that survived a cancelled read.
///
/// The XOR keystream and AEAD nonce advance only for bytes that were actually
/// taken from the socket, so resuming does not replay or skip ciphertext.
#[derive(Default)]
pub struct RecordReader {
    server_random: Vec<u8>,
    header: Vec<u8>,
    body: Vec<u8>,
    body_len: Option<usize>,
}

impl RecordReader {
    pub fn new() -> Self {
        Self::default()
    }

    async fn read_state<S: AsyncReadExt + Unpin>(
        &mut self,
        socket: &mut S,
        peer: &mut Option<AeadState>,
        united: &[u8],
        use_aes: bool,
        mut xor: Option<&mut dyn InboundXor>,
    ) -> EncResult<Vec<u8>> {
        if peer.is_none() {
            while self.server_random.len() < 16 {
                let wanted = (16 - self.server_random.len()).min(8192);
                let mut buffer = vec![0u8; wanted];
                let count = socket.read(&mut buffer).await?;
                if count == 0 {
                    return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
                }
                self.server_random.extend_from_slice(&buffer[..count]);
            }
            *peer = Some(AeadState::new(&self.server_random, united, use_aes));
            if let Some(xor) = xor.as_mut() {
                xor.install(united, &self.server_random);
            }
        }
        append_raw(socket, &mut self.header, 5, &mut xor).await?;
        if self.body_len.is_none() {
            self.body_len = Some(decode_header(&self.header)?);
        }
        append_raw(socket, &mut self.body, self.body_len.unwrap(), &mut xor).await?;
        let plain = peer
            .as_mut()
            .expect("peer initialized")
            .open(&self.body, &self.header)?;
        self.header.clear();
        self.body.clear();
        self.body_len = None;
        Ok(plain)
    }
}

trait InboundXor: Send {
    fn apply(&mut self, bytes: &mut [u8]);
    fn install(&mut self, united: &[u8], random: &[u8]);
}
impl InboundXor for XorState {
    fn apply(&mut self, bytes: &mut [u8]) {
        self.apply_inbound(bytes);
    }
    fn install(&mut self, united: &[u8], random: &[u8]) {
        self.inbound = Some(new_ctr(united, random));
    }
}
impl InboundXor for DirectionXor {
    fn apply(&mut self, bytes: &mut [u8]) {
        self.apply(bytes, true);
    }
    fn install(&mut self, united: &[u8], random: &[u8]) {
        self.cipher = Some(new_ctr(united, random));
    }
}
async fn append_raw<S: AsyncReadExt + Unpin>(
    socket: &mut S,
    target: &mut Vec<u8>,
    length: usize,
    xor: &mut Option<&mut dyn InboundXor>,
) -> EncResult<()> {
    let mut buffer = [0u8; 8192];
    while target.len() < length {
        let wanted = (length - target.len()).min(buffer.len());
        let count = socket.read(&mut buffer[..wanted]).await?;
        if count == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
        if let Some(xor) = xor.as_mut() {
            xor.apply(&mut buffer[..count]);
        }
        target.extend_from_slice(&buffer[..count]);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VlessRequest {
    pub uuid: [u8; 16],
    pub command: u8,
    pub address: String,
    pub port: u16,
}
pub const VERSION: u8 = 0;
pub const COMMAND_TCP: u8 = 1;
pub const COMMAND_UDP: u8 = 2;

impl VlessRequest {
    pub fn tcp(uuid: [u8; 16], address: &str, port: u16) -> Self {
        Self::new(uuid, COMMAND_TCP, address, port)
    }
    pub fn udp(uuid: [u8; 16], address: &str, port: u16) -> Self {
        Self::new(uuid, COMMAND_UDP, address, port)
    }
    fn new(uuid: [u8; 16], command: u8, address: &str, port: u16) -> Self {
        Self {
            uuid,
            command,
            address: address.to_owned(),
            port,
        }
    }
    pub fn encode(&self) -> Vec<u8> {
        // A malformed domain cannot be encoded; the caller supplied it from
        // config or a decoded header, so surface it as an empty request that
        // the peer rejects rather than panicking here.
        self.try_encode().unwrap_or_default()
    }

    pub fn try_encode(&self) -> EncResult<Vec<u8>> {
        let mut out = Vec::with_capacity(64);
        out.push(VERSION);
        out.extend_from_slice(&self.uuid);
        out.push(0);
        out.push(self.command);
        if self.command != crate::vless_mux::COMMAND_MUX {
            write_address(&mut out, &self.address, self.port)?;
        }
        Ok(out)
    }
    pub fn decode(bytes: &[u8]) -> EncResult<(Self, usize)> {
        if bytes.len() < 19 {
            return Err(EncError::Record("VLESS request is truncated".into()));
        }
        if bytes[0] != VERSION {
            return Err(EncError::Record(format!(
                "unsupported VLESS version {}",
                bytes[0]
            )));
        }
        let uuid = <[u8; 16]>::try_from(&bytes[1..17]).unwrap();
        let command_at = 18 + usize::from(bytes[17]);
        if bytes.len() <= command_at {
            return Err(EncError::Record("VLESS command is missing".into()));
        }
        let command = bytes[command_at];
        if command == crate::vless_mux::COMMAND_MUX {
            // Command 3 carries no address bytes.
            return Ok((
                Self {
                    uuid,
                    command,
                    address: crate::vless_mux::MUX_ADDRESS.to_owned(),
                    port: 0,
                },
                command_at + 1,
            ));
        }
        let (address, port, consumed) = read_address(&bytes[command_at + 1..])?;
        Ok((
            Self {
                uuid,
                command,
                address,
                port,
            },
            command_at + 1 + consumed,
        ))
    }
}

pub fn encode_response() -> [u8; 2] {
    [VERSION, 0]
}
pub fn decode_response(bytes: &[u8]) -> EncResult<usize> {
    if bytes.len() < 2 || bytes[0] != VERSION {
        return Err(EncError::Record("invalid VLESS response".into()));
    }
    let consumed = 2 + usize::from(bytes[1]);
    if bytes.len() < consumed {
        return Err(EncError::Record("truncated VLESS response addons".into()));
    }
    Ok(consumed)
}

fn write_address(out: &mut Vec<u8>, address: &str, port: u16) -> EncResult<()> {
    out.extend_from_slice(&port.to_be_bytes());
    if let Ok(ip) = address.parse::<Ipv4Addr>() {
        out.push(1);
        out.extend_from_slice(&ip.octets());
    } else if let Ok(ip) = address.parse::<Ipv6Addr>() {
        out.push(3);
        out.extend_from_slice(&ip.octets());
    } else {
        let length = u8::try_from(address.len())
            .map_err(|_| EncError::Record("VLESS domain exceeds 255 bytes".into()))?;
        if length == 0 {
            return Err(EncError::Record("VLESS domain is empty".into()));
        }
        out.push(2);
        out.push(length);
        out.extend_from_slice(address.as_bytes());
    }
    Ok(())
}

fn read_address(bytes: &[u8]) -> EncResult<(String, u16, usize)> {
    if bytes.len() < 4 {
        return Err(EncError::Record("VLESS address is truncated".into()));
    }
    let port = u16::from_be_bytes([bytes[0], bytes[1]]);
    match bytes[2] {
        1 if bytes.len() >= 7 => Ok((
            Ipv4Addr::new(bytes[3], bytes[4], bytes[5], bytes[6]).to_string(),
            port,
            7,
        )),
        2 => {
            let len = usize::from(
                *bytes
                    .get(3)
                    .ok_or_else(|| EncError::Record("truncated domain".into()))?,
            );
            let end = 4 + len;
            if len == 0 || bytes.len() < end {
                return Err(EncError::Record("truncated VLESS domain".into()));
            }
            let domain = std::str::from_utf8(&bytes[4..end])
                .map_err(|_| EncError::Record("domain is not UTF-8".into()))?
                .to_owned();
            Ok((domain, port, end))
        }
        3 if bytes.len() >= 19 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&bytes[3..19]);
            Ok((Ipv6Addr::from(octets).to_string(), port, 19))
        }
        other => Err(EncError::Record(format!("unknown address type {other}"))),
    }
}

pub fn parse_uuid(raw: &str) -> EncResult<[u8; 16]> {
    Ok(*uuid::Uuid::parse_str(raw)
        .map_err(|_| EncError::Parameter(format!("invalid UUID: {raw}")))?
        .as_bytes())
}

pub struct GeneratedKeys {
    pub decryption: String,
    pub encryption: String,
    pub uuid: String,
}

pub fn generate_keys(
    kind: &str,
    appearance: &str,
    ticket: &str,
    rtt: &str,
    server_padding: &str,
    client_padding: &str,
) -> EncResult<GeneratedKeys> {
    let (server_key, client_key) = match kind {
        "x25519" => {
            let secret = StaticSecret::random_from_rng(rand::thread_rng());
            let public = PublicKey::from(&secret);
            (
                URL_SAFE_NO_PAD.encode(secret.to_bytes()),
                URL_SAFE_NO_PAD.encode(public.as_bytes()),
            )
        }
        "mlkem768" => {
            let mut seed = [0u8; 64];
            rand::thread_rng().fill_bytes(&mut seed);
            let (d, z) = seed.split_at(32);
            let (encapsulation, _) =
                KG::keygen_from_seed(d.try_into().unwrap(), z.try_into().unwrap());
            (
                URL_SAFE_NO_PAD.encode(seed),
                URL_SAFE_NO_PAD.encode(encapsulation.into_bytes()),
            )
        }
        other => return Err(EncError::Parameter(format!("unknown key type: {other}"))),
    };
    let server_middle = if server_padding.is_empty() {
        ticket.to_owned()
    } else {
        format!("{ticket}.{server_padding}")
    };
    let client_middle = if client_padding.is_empty() {
        rtt.to_owned()
    } else {
        format!("{rtt}.{client_padding}")
    };
    Ok(GeneratedKeys {
        decryption: format!("mlkem768x25519plus.{appearance}.{server_middle}.{server_key}"),
        encryption: format!("mlkem768x25519plus.{appearance}.{client_middle}.{client_key}"),
        uuid: uuid::Uuid::new_v4().to_string(),
    })
}

pub fn share_uri(
    id: &str,
    host: &str,
    port: u16,
    encryption: &str,
    network: &str,
    remark: &str,
) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    format!(
        "vless://{id}@{host}:{port}?encryption={}&security=none&type={}#{}",
        url_encode(encryption),
        url_encode(network),
        url_encode(remark)
    )
}

fn url_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}
fn aes_hardware() -> bool {
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    {
        std::is_x86_feature_detected!("aes") && std::is_x86_feature_detected!("pclmulqdq")
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "x86")))]
    {
        false
    }
}

/// One XUDP packet as carried on a VLESS command-2 stream.
///
/// The body is the same metadata block as a Mux frame (`common/xudp/xudp.go`
/// `PacketWriter`): `uint16 length | uint16 session id | status | option
/// | [network, port, address] | [uint16 payload length | payload]`. The first
/// packet uses status `New` and carries the target; later packets use `Keep`
/// and repeat the address of that datagram.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XudpPacket {
    pub session_id: u16,
    pub address: String,
    pub port: u16,
    pub payload: Vec<u8>,
}

pub fn encode_xudp_packet(payload: &[u8]) -> EncResult<Vec<u8>> {
    encode_xudp_packet_to("0.0.0.0", 0, payload)
}

/// Encodes one XUDP `New` datagram for `host:port`.
pub fn encode_xudp_packet_to(host: &str, port: u16, payload: &[u8]) -> EncResult<Vec<u8>> {
    if payload.len() > u16::MAX as usize {
        return Err(EncError::Record("XUDP packet exceeds 65535 bytes".into()));
    }
    crate::vless_mux::MuxFrame::open_udp(0, host, port, payload, None)
        .and_then(|frame| frame.encode())
}

/// Decodes every XUDP packet in `packet`. Returns each payload with its own
/// source address, which is how a VLESS UDP stream carries many targets.
pub fn decode_xudp_packets(packet: &[u8]) -> EncResult<Vec<XudpPacket>> {
    let mut out = Vec::new();
    let mut rest = packet;
    while !rest.is_empty() {
        let (frame, consumed) = crate::vless_mux::MuxFrame::decode(rest)?;
        let address = frame.address.clone().unwrap_or_default();
        let port = frame.port.unwrap_or(0);
        out.push(XudpPacket {
            session_id: frame.session_id,
            address,
            port,
            payload: frame.payload,
        });
        rest = &rest[consumed..];
    }
    Ok(out)
}

/// Decodes the leading XUDP packets of `packet`.
///
/// Returns `None` when the slice holds less than one whole packet, so a caller
/// can wait for more bytes instead of failing a stream that is still arriving.
pub fn try_decode_xudp_packets(packet: &[u8]) -> EncResult<Option<(Vec<XudpPacket>, usize)>> {
    let mut out = Vec::new();
    let mut consumed = 0usize;
    let mut rest = packet;
    while !rest.is_empty() {
        match crate::vless_mux::MuxFrame::decode(rest) {
            Ok((frame, used)) => {
                out.push(XudpPacket {
                    session_id: frame.session_id,
                    address: frame.address.clone().unwrap_or_default(),
                    port: frame.port.unwrap_or(0),
                    payload: frame.payload,
                });
                consumed += used;
                rest = &rest[used..];
            }
            Err(error) if is_truncated(&error) => break,
            Err(error) => return Err(error),
        }
    }
    Ok((!out.is_empty()).then_some((out, consumed)))
}

fn is_truncated(error: &EncError) -> bool {
    matches!(error, EncError::Record(message) if message.contains("truncated"))
}

/// Backwards-compatible single-packet decode used by tests and older call
/// sites. Returns the first payload and the bytes it consumed.
pub fn decode_xudp_packet(packet: &[u8]) -> EncResult<(Vec<u8>, usize)> {
    if packet.len() < 2 {
        return Err(EncError::Record("XUDP packet is truncated".into()));
    }
    let (frame, consumed) = crate::vless_mux::MuxFrame::decode(packet)?;
    if frame.payload.is_empty() {
        return Err(EncError::Record("XUDP payload is truncated".into()));
    }
    Ok((frame.payload, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_reference_string_and_round_trips_keys() {
        let generated = generate_keys("mlkem768", "xorpub", "600s", "0rtt", "", "").unwrap();
        let server = parse_encryption(&generated.decryption, false).unwrap();
        let client = parse_encryption(&generated.encryption, true).unwrap();
        assert_eq!(server.appearance, Appearance::XorPub);
        assert_eq!(server.seconds_from, 600);
        assert_eq!(client.rtt, RttMode::Zero);
        assert_eq!(server.keys[0].len(), 64);
        assert_eq!(client.keys[0].len(), MLKEM_EK_LEN);
        assert!(share_uri(
            &generated.uuid,
            "203.0.113.10",
            443,
            &generated.encryption,
            "tcp",
            "node 1"
        )
        .starts_with("vless://"));
    }
    #[test]
    fn vless_header_round_trip() {
        let request = VlessRequest::tcp([7; 16], "example.com", 443);
        let encoded = request.encode();
        assert_eq!(encoded[0], VERSION);
        let (decoded, consumed) = VlessRequest::decode(&encoded).unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded, request);
        let mut rejected = encoded.clone();
        rejected[0] = 1;
        assert!(VlessRequest::decode(&rejected)
            .unwrap_err()
            .to_string()
            .contains("unsupported VLESS version"));
        assert_eq!(encode_response(), [VERSION, 0]);
        assert!(decode_response(&[1, 0]).is_err());
        let mux = VlessRequest {
            uuid: [7; 16],
            command: crate::vless_mux::COMMAND_MUX,
            address: String::new(),
            port: 0,
        };
        let encoded = mux.encode();
        assert_eq!(encoded.len(), 19);
        assert_eq!(encoded[0], VERSION);
        assert_eq!(encoded[18], crate::vless_mux::COMMAND_MUX);
        let (decoded, consumed) = VlessRequest::decode(&encoded).unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded.command, mux.command);
        assert_eq!(decoded.uuid, mux.uuid);
        assert_eq!(decoded.address, crate::vless_mux::MUX_ADDRESS);
        assert_eq!(decoded.port, 0);
        let mut followed = encoded.clone();
        followed.extend_from_slice(&[9, 9]);
        let (decoded, consumed) = VlessRequest::decode(&followed).unwrap();
        assert_eq!(
            (consumed, decoded.command),
            (19, crate::vless_mux::COMMAND_MUX)
        );
    }
    #[tokio::test]
    async fn encrypted_session_round_trip() {
        let generated =
            generate_keys("x25519", "random", "0s", "1rtt", "100-35-40", "100-35-40").unwrap();
        let server =
            ServerInstance::new(&parse_encryption(&generated.decryption, false).unwrap()).unwrap();
        let client =
            ClientInstance::new(&parse_encryption(&generated.encryption, true).unwrap()).unwrap();
        let (mut left, mut right) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let mut session = server.handshake(&mut right).await.unwrap();
            let request = session.read_record(&mut right).await.unwrap();
            session
                .write_record(&mut right, &encode_response())
                .await
                .unwrap();
            session.write_record(&mut right, b"pong").await.unwrap();
            request
        });
        let mut session = client.handshake(&mut left).await.unwrap();
        session
            .write_record(
                &mut left,
                &VlessRequest::tcp([9; 16], "1.2.3.4", 80).encode(),
            )
            .await
            .unwrap();
        assert_eq!(
            session.read_record(&mut left).await.unwrap(),
            encode_response()
        );
        assert_eq!(session.read_record(&mut left).await.unwrap(), b"pong");
        assert_eq!(
            VlessRequest::decode(&server_task.await.unwrap())
                .unwrap()
                .0
                .address,
            "1.2.3.4"
        );
    }

    #[test]
    fn socks_udp_round_trips_through_xudp() {
        let socks = crate::socks5::encode_udp_packet("203.0.113.10", 53, b"query");
        let (host, port, payload) = crate::socks5::decode_udp_packet(&socks).unwrap();
        let xudp = encode_xudp_packet_to(&host, port, &payload).unwrap();
        let packets = decode_xudp_packets(&xudp).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].address, host);
        assert_eq!(packets[0].port, port);
        let returned = crate::socks5::encode_udp_packet(
            &packets[0].address,
            packets[0].port,
            &packets[0].payload,
        );
        assert_eq!(returned, socks);
    }

    /// `common/xudp/xudp.go` `PacketWriter`: a `New` UDP frame is
    /// `uint16 length | uint16 session | 0x01 | 0x01 | 0x02 | port | addr
    /// | uint16 payload length | payload`.
    #[test]
    fn xudp_new_frame_matches_xray_wire_bytes() {
        let packet = encode_xudp_packet_to("203.0.113.10", 53, &[1, 2, 3, 4]).unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x0C][..],
            &[
                0x00, 0x00, 0x01, 0x01, 0x02, 0x00, 0x35, 0x01, 203, 0, 113, 10,
            ],
            &[0x00, 0x04],
            &[1, 2, 3, 4],
        ]
        .concat();
        assert_eq!(packet, expected);
        let packets = decode_xudp_packets(&expected).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].address, "203.0.113.10");
        assert_eq!(packets[0].port, 53);
        assert_eq!(packets[0].payload, vec![1, 2, 3, 4]);
    }

    /// A `Keep` UDP frame repeats the address of its own datagram, so one
    /// stream can carry several targets.
    #[test]
    fn xudp_keep_frames_keep_their_own_address() {
        let mut stream = encode_xudp_packet_to("1.1.1.1", 53, b"a").unwrap();
        stream.extend_from_slice(&encode_xudp_packet_to("1.0.0.1", 123, b"bb").unwrap());
        let packets = decode_xudp_packets(&stream).unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(
            (
                packets[0].address.as_str(),
                packets[0].port,
                packets[0].payload.clone()
            ),
            ("1.1.1.1", 53, b"a".to_vec())
        );
        assert_eq!(
            (
                packets[1].address.as_str(),
                packets[1].port,
                packets[1].payload.clone()
            ),
            ("1.0.0.1", 123, b"bb".to_vec())
        );
    }

    /// A partial frame must be reported as "wait for more bytes", not dropped.
    #[test]
    fn xudp_partial_frame_waits_for_more_bytes() {
        let packet = encode_xudp_packet_to("1.1.1.1", 53, b"abc").unwrap();
        assert_eq!(
            try_decode_xudp_packets(&packet[..packet.len() - 1]).unwrap(),
            None
        );
        assert_eq!(try_decode_xudp_packets(&[]).unwrap(), None);
        let (packets, consumed) = try_decode_xudp_packets(&packet).unwrap().unwrap();
        assert_eq!(consumed, packet.len());
        assert_eq!(packets[0].payload, b"abc");
    }
}
