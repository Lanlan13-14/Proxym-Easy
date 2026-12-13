//! Xray `proxy/vless/multiplex` frames, carried inside one VLESS command 3
//! connection whose destination is `v1.mux.cool`.
//!
//! Wire layout (`proxy/vless/multiplex/frame.go`):
//!
//! ```text
//! uint16 metadata length          (bytes that follow, EXCLUDING this prefix)
//!    uint16 session id
//!    uint8  session status        (1 New, 2 Keep, 3 End, 4 KeepAlive)
//!    uint8  option bitmask        (0x01 data, 0x02 error)
//!    --- only for New, and for Keep whose first metadata byte is 0x02 ---
//!    uint8  target network        (1 TCP, 2 UDP)
//!    uint16 port                  (port comes FIRST: `PortThenAddress()`)
//!    uint8  address type          (1 IPv4, 2 domain, 3 IPv6)
//!    n      address bytes         (domain is `uint8 length | bytes`)
//!    --- New + data + UDP only: 8 byte XUDP GlobalID, then optional padding ---
//! --- only when option has 0x01 ---
//! uint16 payload length
//! n      payload                 (one datagram, or <= 8 KiB of TCP stream)
//! ```
//!
//! Semantics copied from the reference:
//! * `FrameMetadata.WriteTo` / `encodeBatch` (writer side): a `New` frame always
//!   carries its target; a UDP `New` frame that carries data also carries the
//!   8-byte `GlobalID`; every UDP data frame repeats `network | port | address`
//!   so each datagram keeps its own destination. One frame carries exactly one
//!   UDP packet or at most 8 KiB (`buf.Size`) of TCP stream data.
//! * `FrameMetadata.UnmarshalFromBuffer` / `readBlock` / `copyFramePayload`
//!   (reader side): metadata is limited to 512 bytes, payload to 8192 bytes,
//!   metadata shorter than 4 bytes is fatal, and a `Keep` frame only has a
//!   destination when its first metadata byte is `0x02` (the flag MUST be
//!   checked first, `b.Len() > 4 && b.Byte(4) == TargetNetworkUDP`).
//!
//! Known limitations of this client-side implementation (documented, not
//! silently divergent):
//! * Reverse mux (`readSourceAndLocal`) is not supported: we never write the
//!   optional source/local endpoints after a `New` target, and on decode any
//!   trailing metadata bytes are ignored exactly like `UnmarshalFromBuffer`.
//! * Xray never validates unknown option bits on read, and neither do we; bits
//!   outside `data | error` are preserved but ignored.
//! * A zero-length domain is rejected here. Xray's `addressParser.readAddress`
//!   indexes `domain[0]` unconditionally, which panics on an empty domain, so a
//!   peer that sent one would crash the Go reference too.
//! * `xudp.PacketWriter` drops datagrams whose `length+666 > buf.Size`; this
//!   codec accepts up to 8192 payload bytes because the reference *reader*
//!   (`readBlock(..., buf.Size, ...)`) does too. Encoders here stay within the
//!   reader limit, which is what interoperability needs.

use std::net::{Ipv4Addr, Ipv6Addr};

#[cfg(test)]
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::vless_enc::EncError;

pub const MUX_ADDRESS: &str = "v1.mux.cool";
pub const COMMAND_MUX: u8 = 3;

pub const STATUS_NEW: u8 = 0x01;
pub const STATUS_KEEP: u8 = 0x02;
pub const STATUS_END: u8 = 0x03;
pub const STATUS_KEEPALIVE: u8 = 0x04;

pub const OPTION_DATA: u8 = 0x01;
pub const OPTION_ERROR: u8 = 0x02;

pub const NETWORK_TCP: u8 = 0x01;
pub const NETWORK_UDP: u8 = 0x02;

pub const ADDRESS_IPV4: u8 = 0x01;
pub const ADDRESS_DOMAIN: u8 = 0x02;
pub const ADDRESS_IPV6: u8 = 0x03;

/// `readBlock(..., 512, "invalid metalen ")`.
pub const MAX_METADATA: usize = 512;
/// `buf.Size` and both the TCP split size in `encodeBatch` and the payload
/// limit of `readBlock(..., buf.Size, "packet size too large: ")`.
pub const MAX_PAYLOAD: usize = 8192;
/// Xray refuses a new id once `count == 65535` (`TryAdmit`).
pub const MAX_SESSIONS: usize = 65535;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MuxFrame {
    pub session_id: u16,
    pub status: u8,
    pub option: u8,
    /// Target network, present for `New` and for UDP `Keep` frames only.
    pub network: Option<u8>,
    pub address: Option<String>,
    pub port: Option<u16>,
    /// XUDP `GlobalID`, present only on a UDP `New` frame that carries data.
    pub global_id: Option<[u8; 8]>,
    pub payload: Vec<u8>,
}

impl MuxFrame {
    pub fn open(
        session_id: u16,
        address: &str,
        port: u16,
        payload: &[u8],
    ) -> Result<Self, EncError> {
        check_payload(payload)?;
        Ok(Self {
            session_id,
            status: STATUS_NEW,
            option: if payload.is_empty() { 0 } else { OPTION_DATA },
            network: Some(NETWORK_TCP),
            address: Some(address.to_owned()),
            port: Some(port),
            global_id: None,
            payload: payload.to_vec(),
        })
    }

    /// A UDP `New` frame. `global_id` is written only when the frame carries
    /// data, exactly like `FrameMetadata.WriteTo`.
    pub fn open_udp(
        session_id: u16,
        address: &str,
        port: u16,
        payload: &[u8],
        global_id: Option<[u8; 8]>,
    ) -> Result<Self, EncError> {
        check_payload(payload)?;
        Ok(Self {
            session_id,
            status: STATUS_NEW,
            option: if payload.is_empty() { 0 } else { OPTION_DATA },
            network: Some(NETWORK_UDP),
            address: Some(address.to_owned()),
            port: Some(port),
            global_id: global_id.filter(|_| !payload.is_empty()),
            payload: payload.to_vec(),
        })
    }

    /// A TCP stream `Keep` frame: no destination, only payload.
    pub fn data(session_id: u16, payload: &[u8]) -> Result<Self, EncError> {
        check_payload(payload)?;
        if payload.is_empty() {
            return Err(EncError::Record("mux data frame is empty".into()));
        }
        Ok(Self {
            session_id,
            status: STATUS_KEEP,
            option: OPTION_DATA,
            network: None,
            address: None,
            port: None,
            global_id: None,
            payload: payload.to_vec(),
        })
    }

    /// A UDP `Keep` frame: one whole datagram plus its own destination.
    pub fn packet(
        session_id: u16,
        address: &str,
        port: u16,
        payload: &[u8],
    ) -> Result<Self, EncError> {
        check_payload(payload)?;
        if payload.is_empty() {
            return Err(EncError::Record("mux UDP packet is empty".into()));
        }
        Ok(Self {
            session_id,
            status: STATUS_KEEP,
            option: OPTION_DATA,
            network: Some(NETWORK_UDP),
            address: Some(address.to_owned()),
            port: Some(port),
            global_id: None,
            payload: payload.to_vec(),
        })
    }

    pub fn end(session_id: u16, failed: bool) -> Self {
        Self {
            session_id,
            status: STATUS_END,
            option: if failed { OPTION_ERROR } else { 0 },
            network: None,
            address: None,
            port: None,
            global_id: None,
            payload: Vec::new(),
        }
    }

    /// A heartbeat: `SessionStatusKeepAlive`, four metadata bytes, no payload.
    pub fn keepalive(session_id: u16) -> Self {
        Self {
            session_id,
            status: STATUS_KEEPALIVE,
            option: 0,
            network: None,
            address: None,
            port: None,
            global_id: None,
            payload: Vec::new(),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, EncError> {
        if !matches!(
            self.status,
            STATUS_NEW | STATUS_KEEP | STATUS_END | STATUS_KEEPALIVE
        ) {
            return Err(EncError::Record(format!(
                "unknown mux status {}",
                self.status
            )));
        }
        if self.option & !(OPTION_DATA | OPTION_ERROR) != 0 {
            return Err(EncError::Record("unknown mux option".into()));
        }
        if self.payload.len() > MAX_PAYLOAD {
            return Err(EncError::Record(
                "mux payload exceeds the frame limit".into(),
            ));
        }
        let data = self.option & OPTION_DATA != 0;
        if !data && !self.payload.is_empty() {
            return Err(EncError::Record(
                "mux payload requires the data option".into(),
            ));
        }
        let mut body = Vec::with_capacity(32 + self.payload.len());
        body.extend_from_slice(&self.session_id.to_be_bytes());
        body.push(self.status);
        body.push(self.option);
        match self.status {
            STATUS_NEW => {
                let network = self
                    .network
                    .ok_or_else(|| EncError::Record("mux target network is missing".into()))?;
                if !matches!(network, NETWORK_TCP | NETWORK_UDP) {
                    return Err(EncError::Record(format!("unknown mux network {network}")));
                }
                let address = self
                    .address
                    .as_deref()
                    .ok_or_else(|| EncError::Record("mux target is missing".into()))?;
                let port = self
                    .port
                    .ok_or_else(|| EncError::Record("mux port is missing".into()))?;
                body.push(network);
                write_address(&mut body, address, port)?;
                if network == NETWORK_UDP && data {
                    // `FrameMetadata.WriteTo` writes the GlobalID whenever the
                    // buffer owns a UDP destination, i.e. for data frames.
                    if let Some(global_id) = self.global_id {
                        body.extend_from_slice(&global_id);
                    }
                }
            }
            // `else if b.UDP != nil` in `FrameMetadata.WriteTo`: a data frame
            // repeats its destination only when it carries a UDP packet.
            STATUS_KEEP => {
                if self.network == Some(NETWORK_UDP) {
                    let address = self
                        .address
                        .as_deref()
                        .ok_or_else(|| EncError::Record("mux packet target is missing".into()))?;
                    let port = self
                        .port
                        .ok_or_else(|| EncError::Record("mux packet port is missing".into()))?;
                    body.push(NETWORK_UDP);
                    write_address(&mut body, address, port)?;
                } else if self.network.is_some() || self.address.is_some() || self.port.is_some() {
                    return Err(EncError::Record(
                        "mux data frame destination must be UDP".into(),
                    ));
                }
            }
            _ => {
                if self.network.is_some() || self.address.is_some() || self.port.is_some() {
                    return Err(EncError::Record(format!(
                        "mux status {} carries no destination",
                        self.status
                    )));
                }
                if self.global_id.is_some() {
                    return Err(EncError::Record(format!(
                        "mux status {} carries no GlobalID",
                        self.status
                    )));
                }
            }
        }
        if body.len() > MAX_METADATA {
            return Err(EncError::Record(format!("invalid metalen {}", body.len())));
        }
        let mut out = Vec::with_capacity(4 + body.len() + self.payload.len());
        out.extend_from_slice(&to_u16(body.len())?.to_be_bytes());
        out.extend_from_slice(&body);
        if data {
            out.extend_from_slice(&to_u16(self.payload.len())?.to_be_bytes());
            out.extend_from_slice(&self.payload);
        }
        Ok(out)
    }

    /// Decodes one complete frame. The returned length is the number of bytes
    /// consumed, so a caller can parse several frames out of one record.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), EncError> {
        match Self::decode_partial(bytes)? {
            Some(decoded) => Ok(decoded),
            None => Err(EncError::Record(format!(
                "truncated mux frame: {} bytes",
                bytes.len()
            ))),
        }
    }

    /// Decodes one frame, returning `Ok(None)` when the slice simply does not
    /// hold all of it yet. Malformed frames are errors even when short, which
    /// is what a streaming carrier needs: only "wait for more" is `None`.
    pub fn decode_partial(bytes: &[u8]) -> Result<Option<(Self, usize)>, EncError> {
        if bytes.len() < 2 {
            return Ok(None);
        }
        let meta_len = usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
        if meta_len > MAX_METADATA {
            return Err(EncError::Record(format!("invalid metalen {meta_len}")));
        }
        if bytes.len() < 2 + meta_len {
            return Ok(None);
        }
        let meta = &bytes[2..2 + meta_len];
        if meta.len() < 4 {
            return Err(EncError::Record(format!(
                "insufficient buffer: {}",
                meta.len()
            )));
        }
        let session_id = u16::from_be_bytes([meta[0], meta[1]]);
        let status = meta[2];
        let option = meta[3];
        if !matches!(
            status,
            STATUS_NEW | STATUS_KEEP | STATUS_END | STATUS_KEEPALIVE
        ) {
            return Err(EncError::Record(format!("unknown mux status {status}")));
        }
        let has_data = option & OPTION_DATA != 0;
        let mut network = None;
        let mut address = None;
        let mut port = None;
        let mut global_id = None;
        // `UnmarshalFromBuffer`: a New frame always carries a target, and a
        // Keep frame carries one only when its first metadata byte is UDP.
        let udp_keep = status == STATUS_KEEP && meta.len() > 4 && meta[4] == NETWORK_UDP;
        if status == STATUS_NEW || udp_keep {
            if meta.len() < 8 {
                return Err(EncError::Record(format!(
                    "insufficient buffer: {}",
                    meta.len()
                )));
            }
            if !matches!(meta[4], NETWORK_TCP | NETWORK_UDP) {
                return Err(EncError::Record(format!("unknown mux network {}", meta[4])));
            }
            let (decoded_address, decoded_port, consumed) = read_address(&meta[5..])?;
            network = Some(meta[4]);
            address = Some(decoded_address);
            port = Some(decoded_port);
            let offset = 5 + consumed;
            if status == STATUS_NEW && network == Some(NETWORK_UDP) && has_data {
                // `copy(f.GlobalID[:], b.Bytes())` with `b.Len() >= 8`; a
                // shorter tail (padding) leaves the id zeroed, i.e. absent.
                if meta.len() - offset >= 8 {
                    global_id = Some(meta[offset..offset + 8].try_into().expect("8 bytes"));
                }
            }
        }
        let mut end = 2 + meta_len;
        let mut payload = Vec::new();
        if has_data {
            if bytes.len() < end + 2 {
                return Ok(None);
            }
            let length = usize::from(u16::from_be_bytes([bytes[end], bytes[end + 1]]));
            if length > MAX_PAYLOAD {
                return Err(EncError::Record(format!("packet size too large: {length}")));
            }
            end += 2;
            if bytes.len() < end + length {
                return Ok(None);
            }
            payload.extend_from_slice(&bytes[end..end + length]);
            end += length;
        }
        Ok(Some((
            Self {
                session_id,
                status,
                option,
                network,
                address,
                port,
                global_id,
                payload,
            },
            end,
        )))
    }

    /// True when this frame carries one UDP datagram with its own destination.
    pub fn is_udp(&self) -> bool {
        self.network == Some(NETWORK_UDP)
    }

    /// True when the peer reported a failed session end.
    pub fn is_failed_end(&self) -> bool {
        self.status == STATUS_END && self.option & OPTION_ERROR != 0
    }
}

pub(crate) async fn read_frame<S>(stream: &mut S) -> Result<MuxFrame, EncError>
where
    S: AsyncRead + Unpin,
{
    let mut prefix = [0u8; 2];
    stream.read_exact(&mut prefix).await?;
    let meta_len = usize::from(u16::from_be_bytes(prefix));
    if meta_len > MAX_METADATA {
        return Err(EncError::Record(format!("invalid metalen {meta_len}")));
    }
    let mut frame = vec![0u8; 2 + meta_len];
    frame[..2].copy_from_slice(&prefix);
    if meta_len != 0 {
        stream.read_exact(&mut frame[2..]).await?;
    }
    // The payload length prefix exists only when the metadata declares data.
    if meta_len >= 4 && frame[5] & OPTION_DATA != 0 {
        let mut size = [0u8; 2];
        stream.read_exact(&mut size).await?;
        let payload_len = usize::from(u16::from_be_bytes(size));
        if payload_len > MAX_PAYLOAD {
            return Err(EncError::Record(format!(
                "packet size too large: {payload_len}"
            )));
        }
        frame.extend_from_slice(&size);
        let offset = frame.len();
        frame.resize(offset + payload_len, 0);
        stream.read_exact(&mut frame[offset..]).await?;
    }
    let (decoded, _) = MuxFrame::decode(&frame)?;
    Ok(decoded)
}

#[cfg(test)]
pub(crate) async fn write_frame<S>(stream: &mut S, frame: &MuxFrame) -> Result<(), EncError>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let bytes = frame.encode()?;
    stream.write_all(&bytes).await?;
    Ok(())
}

fn to_u16(value: usize) -> Result<u16, EncError> {
    u16::try_from(value).map_err(|_| EncError::Record(format!("mux field too large: {value}")))
}

fn check_payload(payload: &[u8]) -> Result<(), EncError> {
    if payload.len() > MAX_PAYLOAD {
        Err(EncError::Record(
            "mux payload exceeds the frame limit".into(),
        ))
    } else {
        Ok(())
    }
}

/// `PortThenAddress().WriteAddressPort`: port first, then type and address.
fn write_address(out: &mut Vec<u8>, address: &str, port: u16) -> Result<(), EncError> {
    out.extend_from_slice(&port.to_be_bytes());
    let address = address.trim();
    // Accept the bracketed spelling of an IPv6 literal as well.
    let unbracketed = address
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(address);
    if let Ok(ip) = unbracketed.parse::<Ipv4Addr>() {
        out.push(ADDRESS_IPV4);
        out.extend_from_slice(&ip.octets());
    } else if let Ok(ip) = unbracketed.parse::<Ipv6Addr>() {
        out.push(ADDRESS_IPV6);
        out.extend_from_slice(&ip.octets());
    } else {
        if address.is_empty() || address.len() > 255 {
            return Err(EncError::Record("mux domain length is invalid".into()));
        }
        out.push(ADDRESS_DOMAIN);
        out.push(u8::try_from(address.len()).expect("length checked above"));
        out.extend_from_slice(address.as_bytes());
    }
    Ok(())
}

/// `addressParser.readAddress` + `readPort` for `PortThenAddress()`.
/// Returns the address, the port, and the bytes consumed.
fn read_address(bytes: &[u8]) -> Result<(String, u16, usize), EncError> {
    if bytes.len() < 3 {
        return Err(EncError::Record(
            "mux address runs past the metadata".into(),
        ));
    }
    let port = u16::from_be_bytes([bytes[0], bytes[1]]);
    match bytes[2] {
        ADDRESS_IPV4 => {
            if bytes.len() < 7 {
                return Err(EncError::Record(
                    "mux IPv4 address runs past the metadata".into(),
                ));
            }
            Ok((
                Ipv4Addr::new(bytes[3], bytes[4], bytes[5], bytes[6]).to_string(),
                port,
                7,
            ))
        }
        ADDRESS_DOMAIN => {
            let len = usize::from(
                *bytes
                    .get(3)
                    .ok_or_else(|| EncError::Record("mux domain runs past the metadata".into()))?,
            );
            // Xray panics on an empty domain (`domain[0]`), so never accept one.
            if len == 0 {
                return Err(EncError::Record("mux domain is empty".into()));
            }
            let end = 4 + len;
            if bytes.len() < end {
                return Err(EncError::Record("mux domain runs past the metadata".into()));
            }
            let domain = std::str::from_utf8(&bytes[4..end])
                .map_err(|_| EncError::Record("mux domain is not UTF-8".into()))?
                .to_owned();
            Ok((domain, port, end))
        }
        ADDRESS_IPV6 => {
            if bytes.len() < 19 {
                return Err(EncError::Record(
                    "mux IPv6 address runs past the metadata".into(),
                ));
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&bytes[3..19]);
            Ok((Ipv6Addr::from(octets).to_string(), port, 19))
        }
        other => Err(EncError::Record(format!(
            "unknown mux address type {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    // ---------------------------------------------------------------- golden
    // Every expectation below is the byte sequence `FrameMetadata.WriteTo`
    // produces for the same frame at xray-core ea4ba94.

    #[test]
    fn new_tcp_matches_reference_wire_bytes() {
        let bytes = MuxFrame::open(7, "example.com", 443, b"hello")
            .unwrap()
            .encode()
            .unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x14][..], // metadata length 20
            &[0x00, 0x07],       // session id
            &[0x01, 0x01],       // New, data
            &[0x01],             // TCP
            &[0x01, 0xBB],       // port 443 first
            &[0x02, 0x0B],       // domain, 11 bytes
            b"example.com",
            &[0x00, 0x05], // payload length
            b"hello",
        ]
        .concat();
        assert_eq!(hex(&bytes), hex(&expected));
        let (decoded, consumed) = MuxFrame::decode(&expected).unwrap();
        assert_eq!(consumed, expected.len());
        assert_eq!(
            decoded,
            MuxFrame::open(7, "example.com", 443, b"hello").unwrap()
        );
        assert_eq!(decoded.network, Some(NETWORK_TCP));
        assert_eq!(decoded.global_id, None);
    }

    #[test]
    fn new_without_payload_has_no_payload_prefix() {
        let bytes = MuxFrame::open(7, "example.com", 443, b"")
            .unwrap()
            .encode()
            .unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x14][..],
            &[0x00, 0x07, 0x01, 0x00, 0x01, 0x01, 0xBB, 0x02, 0x0B],
            b"example.com",
        ]
        .concat();
        assert_eq!(hex(&bytes), hex(&expected));
        let (decoded, consumed) = MuxFrame::decode(&expected).unwrap();
        assert_eq!(consumed, expected.len());
        assert!(decoded.payload.is_empty());
        assert_eq!(decoded.option, 0);
    }

    #[test]
    fn new_udp_with_data_carries_global_id_after_the_address() {
        let global = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let bytes = MuxFrame::open_udp(7, "example.com", 443, b"abc", Some(global))
            .unwrap()
            .encode()
            .unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x1C][..], // 28 bytes of metadata
            &[0x00, 0x07, 0x01, 0x01, 0x02],
            &[0x01, 0xBB, 0x02, 0x0B],
            b"example.com",
            &global,
            &[0x00, 0x03],
            b"abc",
        ]
        .concat();
        assert_eq!(hex(&bytes), hex(&expected));
        let (decoded, consumed) = MuxFrame::decode(&expected).unwrap();
        assert_eq!(consumed, expected.len());
        assert_eq!(decoded.global_id, Some(global));
        assert_eq!(decoded.port, Some(443));
        assert_eq!(decoded.payload, b"abc");
        assert!(decoded.is_udp());
    }

    #[test]
    fn new_udp_without_data_omits_the_global_id() {
        let global = [9u8; 8];
        let bytes = MuxFrame::open_udp(7, "example.com", 443, b"", Some(global))
            .unwrap()
            .encode()
            .unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x14][..],
            &[0x00, 0x07, 0x01, 0x00, 0x02],
            &[0x01, 0xBB, 0x02, 0x0B],
            b"example.com",
        ]
        .concat();
        assert_eq!(hex(&bytes), hex(&expected));
    }

    #[test]
    fn stream_keep_has_four_metadata_bytes_and_no_destination() {
        let bytes = MuxFrame::data(7, b"hello").unwrap().encode().unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x04][..],
            &[0x00, 0x07, 0x02, 0x01],
            &[0x00, 0x05],
            b"hello",
        ]
        .concat();
        assert_eq!(hex(&bytes), hex(&expected));
        let (decoded, consumed) = MuxFrame::decode(&expected).unwrap();
        assert_eq!(consumed, expected.len());
        assert_eq!(decoded.network, None);
        assert_eq!(decoded.address, None);
        assert_eq!(decoded.port, None);
    }

    #[test]
    fn udp_keep_repeats_its_destination() {
        let bytes = MuxFrame::packet(7, "1.2.3.4", 53, b"hi")
            .unwrap()
            .encode()
            .unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x0C][..],
            &[0x00, 0x07, 0x02, 0x01, 0x02],
            &[0x00, 0x35, 0x01, 1, 2, 3, 4],
            &[0x00, 0x02],
            b"hi",
        ]
        .concat();
        assert_eq!(hex(&bytes), hex(&expected));
        let (decoded, consumed) = MuxFrame::decode(&expected).unwrap();
        assert_eq!(consumed, expected.len());
        assert_eq!(decoded.address.as_deref(), Some("1.2.3.4"));
        assert_eq!(decoded.port, Some(53));
        assert_eq!(decoded.option, OPTION_DATA);
    }

    #[test]
    fn ipv6_destination_uses_type_3_and_sixteen_octets() {
        let bytes = MuxFrame::packet(1, "2001:db8::1", 53, b"x")
            .unwrap()
            .encode()
            .unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x18][..], // 4 + 1 + 1 + 2 + 16 = 24
            &[0x00, 0x01, 0x02, 0x01, 0x02, 0x00, 0x35, 0x03],
            &[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            &[0x00, 0x01],
            b"x",
        ]
        .concat();
        assert_eq!(hex(&bytes), hex(&expected));
        let (decoded, _) = MuxFrame::decode(&expected).unwrap();
        assert_eq!(decoded.address.as_deref(), Some("2001:db8::1"));
        // Bracketed input encodes like the bare literal.
        assert_eq!(
            MuxFrame::packet(1, "[2001:db8::1]", 53, b"x")
                .unwrap()
                .encode()
                .unwrap(),
            expected
        );
    }

    #[test]
    fn end_and_keepalive_are_metadata_only() {
        assert_eq!(
            hex(&MuxFrame::end(7, false).encode().unwrap()),
            "000400070300"
        );
        assert_eq!(
            hex(&MuxFrame::end(7, true).encode().unwrap()),
            "000400070302"
        );
        assert_eq!(
            hex(&MuxFrame::keepalive(7).encode().unwrap()),
            "000400070400"
        );
        let (ended, _) = MuxFrame::decode(&MuxFrame::end(7, true).encode().unwrap()).unwrap();
        assert!(ended.is_failed_end());
        assert!(
            !MuxFrame::decode(&MuxFrame::end(7, false).encode().unwrap())
                .unwrap()
                .0
                .is_failed_end()
        );
        let (beat, _) = MuxFrame::decode(&MuxFrame::keepalive(7).encode().unwrap()).unwrap();
        assert_eq!(beat.status, STATUS_KEEPALIVE);
        assert_eq!(beat.option, 0);
        assert!(beat.payload.is_empty());
        assert_eq!(
            MuxFrame::decode(&[0x00, 0x04, 0x00, 0x07, 0x04, 0x00])
                .unwrap()
                .0
                .payload,
            Vec::<u8>::new()
        );
    }

    /// Ports precede addresses (`PortThenAddress()`); swapping them must fail.
    #[test]
    fn destination_is_port_then_address() {
        let bytes = MuxFrame::packet(1, "1.2.3.4", 0x0142, b"x")
            .unwrap()
            .encode()
            .unwrap();
        // metadata: id, status, option, network, port 0x01 0x42, type 1, IPv4
        assert_eq!(
            &bytes[2..13],
            &[0x00, 0x01, 0x02, 0x01, 0x02, 0x01, 0x42, 0x01, 1, 2, 3]
        );
        let (decoded, _) = MuxFrame::decode(&bytes).unwrap();
        assert_eq!(decoded.port, Some(0x0142));
        // An address-first layout must never be read back as UDP/1.2.3.4: the
        // address bytes land on the port field and the port lands on the type.
        let wrong: Vec<u8> = [
            &[0x00u8, 0x08][..],
            &[0x00, 0x01, 0x02, 0x01, 0x02, 0x01, 1, 2, 3, 4],
            &[0x00, 0x00],
        ]
        .concat();
        if let Ok((frame, _)) = MuxFrame::decode(&wrong) {
            assert_ne!(frame.address.as_deref(), Some("1.2.3.4"));
            assert_ne!(frame.port, Some(0x0142));
        }
    }

    // -------------------------------------------------------------- truncated

    /// Every strict prefix of a valid frame is either "need more" or an error,
    /// never a silently short frame.
    #[test]
    fn every_prefix_of_a_frame_is_never_accepted_whole() {
        let frames = [
            MuxFrame::open(7, "example.com", 443, b"hello").unwrap(),
            MuxFrame::open_udp(9, "1.1.1.1", 53, b"q", Some([3u8; 8])).unwrap(),
            MuxFrame::packet(9, "example.com", 53, b"q").unwrap(),
        ];
        for frame in frames {
            let bytes = frame.encode().unwrap();
            for split in 0..bytes.len() {
                match MuxFrame::decode_partial(&bytes[..split]) {
                    Ok(None) => {}
                    Ok(Some((decoded, consumed))) => {
                        assert_eq!(consumed, split, "short frame accepted for {split}");
                        assert_eq!(decoded, frame);
                    }
                    Err(_) => {}
                }
                assert!(
                    MuxFrame::decode(&bytes[..split]).is_err(),
                    "strict decode accepted {} of {} bytes",
                    split,
                    bytes.len()
                );
            }
            assert_eq!(MuxFrame::decode(&bytes).unwrap().0, frame);
        }
    }

    #[test]
    fn structural_truncation_is_an_error_even_when_short() {
        // metadata declared 8 bytes but only 3 present
        assert!(MuxFrame::decode_partial(&[0x00, 0x08, 0x00, 0x01, 0x01])
            .unwrap()
            .is_none());
        // New frame needs at least 4 destination bytes
        let bad = [0x00u8, 0x06, 0x00, 0x01, 0x01, 0x01, 0x01, 0x00];
        assert!(MuxFrame::decode(&bad).is_err());
        // metadata shorter than 4 bytes is fatal
        assert!(MuxFrame::decode(&[0x00, 0x02, 0x00, 0x01]).is_err());
        // missing payload length prefix
        let mut bytes = MuxFrame::data(1, b"x").unwrap().encode().unwrap();
        bytes.truncate(bytes.len() - 3);
        assert!(MuxFrame::decode_partial(&bytes).unwrap().is_none());
        assert!(MuxFrame::decode(&bytes).is_err());
    }

    // ----------------------------------------------------------------- limits

    #[test]
    fn metadata_is_limited_to_512_bytes() {
        assert!(MuxFrame::decode_partial(&[0x02, 0x01]).is_err()); // 513
        assert!(MuxFrame::decode_partial(&[0xFF, 0xFF, 0x00, 0x01]).is_err());
        // A domain too long for the 512-byte metadata budget is refused.
        let long = "a".repeat(600);
        assert!(MuxFrame::packet(1, &long, 53, b"x")
            .unwrap()
            .encode()
            .is_err());
        // 255 bytes is the largest encodable domain and still fits.
        let longest = "a".repeat(255);
        let bytes = MuxFrame::packet(1, &longest, 53, b"x")
            .unwrap()
            .encode()
            .unwrap();
        assert_eq!(
            usize::from(u16::from_be_bytes([bytes[0], bytes[1]])),
            4 + 1 + 2 + 2 + 255
        );
        assert_eq!(
            MuxFrame::decode(&bytes).unwrap().0.address.as_deref(),
            Some(longest.as_str())
        );
        // An empty domain is refused on both sides (Xray panics on one).
        assert!(MuxFrame::packet(1, "", 53, b"x").unwrap().encode().is_err());
        let empty_domain: Vec<u8> = [
            &[0x00u8, 0x09][..],
            &[0x00, 0x01, 0x02, 0x01, 0x02, 0x00, 0x35, 0x02, 0x00],
        ]
        .concat();
        assert!(MuxFrame::decode(&empty_domain).is_err());
    }

    #[test]
    fn payload_is_limited_to_8192_bytes() {
        let mut payload = vec![0u8; MAX_PAYLOAD + 1];
        assert!(MuxFrame::data(1, &payload).is_err());
        assert!(MuxFrame::packet(1, "example.com", 53, &payload).is_err());
        payload.truncate(MAX_PAYLOAD);
        let bytes = MuxFrame::data(1, &payload).unwrap().encode().unwrap();
        assert_eq!(
            MuxFrame::decode(&bytes).unwrap().0.payload.len(),
            MAX_PAYLOAD
        );

        // A declared length past the limit is refused before reading payload.
        let meta = [0x00u8, 0x04, 0x00, 0x01, 0x02, 0x01];
        let mut oversize = meta.to_vec();
        oversize.extend_from_slice(&[0x20, 0x01]); // 8193
        assert!(MuxFrame::decode(&oversize).is_err());

        // A declared length inside the limit but absent payload waits for more.
        let mut short = meta.to_vec();
        short.extend_from_slice(&[0x00, 0x10, 0x00]);
        assert!(MuxFrame::decode_partial(&short).unwrap().is_none());
        assert!(MuxFrame::decode(&short).is_err());
    }

    // -------------------------------------------------------------- malformed

    #[test]
    fn rejects_malformed_destinations_and_statuses() {
        // unknown target network 0x09
        let bad = [0x00u8, 0x08, 0x00, 0x01, 0x01, 0x00, 0x09, 0x00, 0x50, 0x01];
        assert!(MuxFrame::decode(&bad).is_err());
        // unknown address type 0x07
        let bad = [0x00u8, 0x08, 0x00, 0x01, 0x01, 0x00, 0x01, 0x00, 0x50, 0x07];
        assert!(MuxFrame::decode(&bad).is_err());
        // domain length runs past the metadata
        let bad = [
            0x00u8, 0x0A, 0x00, 0x01, 0x01, 0x00, 0x01, 0x00, 0x50, 0x02, 0x40, b'a',
        ];
        assert!(MuxFrame::decode(&bad).is_err());
        // truncated IPv4
        let bad = [
            0x00u8, 0x08, 0x00, 0x01, 0x01, 0x00, 0x01, 0x00, 0x50, 0x01, 1,
        ];
        assert!(MuxFrame::decode(&bad).is_err());
        // unknown status 0x09
        assert!(MuxFrame::decode(&[0x00, 0x04, 0x00, 0x01, 0x09, 0x00]).is_err());
        // status 0 must not be accepted
        assert!(MuxFrame::decode(&[0x00, 0x04, 0x00, 0x01, 0x00, 0x00]).is_err());
    }

    #[test]
    fn unknown_option_bits_are_preserved_not_rejected() {
        // Xray keeps `bitmask.Byte` verbatim, so decoding stays permissive...
        let bytes = [0x00u8, 0x04, 0x00, 0x01, 0x04, 0x08];
        let (decoded, consumed) = MuxFrame::decode(&bytes).unwrap();
        assert_eq!((decoded.option, consumed), (0x08, 6));
        // ...while encoding refuses to invent bits.
        let mut frame = MuxFrame::keepalive(1);
        frame.option = 0x08;
        assert!(frame.encode().is_err());
    }

    /// Only a UDP `Keep` carries a destination; a TCP-ish first byte must be
    /// treated as plain stream data.
    #[test]
    fn keep_destination_requires_the_udp_flag() {
        // Keep + data whose metadata carries a destination: only `0x02` in the
        // first metadata byte after the option makes it a destination.
        let build = |network: u8| {
            let meta_len = 4 + 1 + 2 + 1 + 4;
            let mut bytes: Vec<u8> = Vec::new();
            bytes.extend_from_slice(&u16::try_from(meta_len).unwrap().to_be_bytes());
            bytes.extend_from_slice(&[0x00, 0x01, STATUS_KEEP, OPTION_DATA, network]);
            bytes.extend_from_slice(&[0x00, 0x35, ADDRESS_IPV4, 1, 2, 3, 4]);
            bytes.extend_from_slice(&[0x00, 0x07]);
            bytes.extend_from_slice(b"payload");
            bytes
        };
        let tcp_flagged = MuxFrame::decode(&build(NETWORK_TCP)).unwrap();
        assert_eq!(tcp_flagged.1, build(NETWORK_TCP).len());
        assert_eq!(tcp_flagged.0.network, None);
        assert_eq!(tcp_flagged.0.address, None);
        assert_eq!(tcp_flagged.0.payload, b"payload");
        let udp_flagged = MuxFrame::decode(&build(NETWORK_UDP)).unwrap();
        assert_eq!(udp_flagged.1, build(NETWORK_UDP).len());
        assert_eq!(udp_flagged.0.address.as_deref(), Some("1.2.3.4"));
        assert_eq!(udp_flagged.0.port, Some(53));
        assert_eq!(udp_flagged.0.payload, b"payload");
        // An unknown first byte is not a destination either (no 8-byte check).
        let unknown = MuxFrame::decode(&build(0x09)).unwrap();
        assert_eq!(unknown.0.network, None);
        assert_eq!(unknown.0.payload, b"payload");
    }

    /// `UnmarshalFromBuffer` ignores trailing metadata bytes (reverse-mux
    /// endpoints are absent here), so padding must not break decoding.
    #[test]
    fn trailing_metadata_padding_is_ignored() {
        let plain = MuxFrame::open(1, "example.com", 80, b"x")
            .unwrap()
            .encode()
            .unwrap();
        let meta_len = usize::from(u16::from_be_bytes([plain[0], plain[1]]));
        let mut padded: Vec<u8> = Vec::new();
        padded.extend_from_slice(&u16::try_from(meta_len + 3).unwrap().to_be_bytes());
        padded.extend_from_slice(&plain[2..2 + meta_len]);
        padded.extend_from_slice(&[0x00, 0x00, 0x00]);
        padded.extend_from_slice(&plain[2 + meta_len..]);
        let (decoded, consumed) = MuxFrame::decode(&padded).unwrap();
        assert_eq!(consumed, padded.len());
        assert_eq!(decoded.payload, b"x");
        assert_eq!(decoded.address.as_deref(), Some("example.com"));
    }

    // -------------------------------------------------------------- streaming

    #[tokio::test]
    async fn read_frame_tracks_the_exact_record_length() {
        let mut wire = MuxFrame::packet(9, "127.0.0.1", 53, b"query")
            .unwrap()
            .encode()
            .unwrap();
        wire.extend_from_slice(&MuxFrame::data(9, b"tail").unwrap().encode().unwrap());
        wire.extend_from_slice(&MuxFrame::keepalive(9).encode().unwrap());
        let wire_len = wire.len();
        let mut cursor = std::io::Cursor::new(wire);
        let first = read_frame(&mut cursor).await.unwrap();
        assert!(first.is_udp());
        assert_eq!(first.payload, b"query");
        let second = read_frame(&mut cursor).await.unwrap();
        assert_eq!(second.payload, b"tail");
        assert_eq!(second.network, None);
        let third = read_frame(&mut cursor).await.unwrap();
        assert_eq!(third.status, STATUS_KEEPALIVE);
        assert_eq!(cursor.position() as usize, wire_len);
    }

    #[tokio::test]
    async fn read_frame_reports_truncation_as_unexpected_eof() {
        let bytes = MuxFrame::open(7, "example.com", 443, b"hello")
            .unwrap()
            .encode()
            .unwrap();
        for cut in [1usize, 3, 10, bytes.len() - 1] {
            let mut cursor = std::io::Cursor::new(bytes[..cut].to_vec());
            let error = read_frame(&mut cursor).await.unwrap_err();
            assert!(
                matches!(&error, EncError::Io(io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
                "cut {cut} gave {error:?}"
            );
        }
        // Oversize metadata is rejected without waiting for its bytes.
        let mut cursor = std::io::Cursor::new(vec![0xFFu8, 0xFF]);
        assert!(matches!(
            read_frame(&mut cursor).await,
            Err(EncError::Record(_))
        ));
        // Oversize payload is rejected from its declared length alone.
        let mut wire = MuxFrame::data(1, b"x").unwrap().encode().unwrap();
        let tail = wire.len() - 3;
        wire.truncate(tail);
        wire.extend_from_slice(&[0x20, 0x01]);
        let mut cursor = std::io::Cursor::new(wire);
        assert!(matches!(
            read_frame(&mut cursor).await,
            Err(EncError::Record(_))
        ));
    }

    #[tokio::test]
    async fn write_frame_matches_encode() {
        let frame = MuxFrame::open_udp(7, "2001:db8::2", 53, b"q", Some([7u8; 8])).unwrap();
        let mut written = Vec::new();
        write_frame(&mut std::io::Cursor::new(&mut written), &frame)
            .await
            .unwrap();
        assert_eq!(written, frame.encode().unwrap());
    }

    // ------------------------------------------------------------ session ids

    #[test]
    fn session_ids_cover_the_full_reference_range() {
        assert_eq!(MAX_SESSIONS, 65535);
        for id in 1..=u16::MAX {
            let bytes = MuxFrame::keepalive(id).encode().unwrap();
            assert_eq!(MuxFrame::decode(&bytes).unwrap().0.session_id, id);
        }
        assert_eq!(MAX_SESSIONS, usize::from(u16::MAX));
    }
}
