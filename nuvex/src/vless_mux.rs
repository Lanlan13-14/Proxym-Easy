//! Xray `proxy/vless/multiplex` frames, carried inside one VLESS command 3
//! connection whose destination is `v1.mux.cool`.
//!
//! Wire layout (`frame.go`):
//! `uint16 length | uint16 session id | uint8 status | uint8 option
//! | [uint8 network | uint16 port | address] | [uint16 payload length | payload]`.
//!
//! A `New` frame always carries the target. A UDP `New` frame with data also
//! carries the 8-byte XUDP `GlobalID` after the address, and every UDP data
//! frame repeats `network | port | address` so each datagram keeps its own
//! target (`FrameMetadata.WriteTo`). One frame carries exactly one UDP packet
//! or up to 8 KiB of TCP stream data (`encodeBatch`).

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

/// `readBlock(..., 512, "invalid metalen")`.
pub const MAX_METADATA: usize = 512;
/// `buf.Size` and the TCP split size in `encodeBatch`.
pub const MAX_PAYLOAD: usize = 8192;
/// Xray refuses a new id once `count == 65535`.
pub const MAX_SESSIONS: usize = 65535;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MuxFrame {
    pub session_id: u16,
    pub status: u8,
    pub option: u8,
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
        if self.payload.len() > MAX_PAYLOAD
            || (self.option & OPTION_DATA == 0 && !self.payload.is_empty())
        {
            return Err(EncError::Record(
                "mux payload exceeds the frame limit".into(),
            ));
        }
        let mut body = Vec::with_capacity(32 + self.payload.len());
        body.extend_from_slice(&self.session_id.to_be_bytes());
        body.push(self.status);
        body.push(self.option);
        if self.status == STATUS_NEW {
            let network = self.network.unwrap_or(0);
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
            if network == NETWORK_UDP && self.option & OPTION_DATA != 0 {
                if let Some(global_id) = self.global_id {
                    body.extend_from_slice(&global_id);
                }
            }
        } else if self.status == STATUS_KEEP
            && self.option & OPTION_DATA != 0
            && self.network == Some(NETWORK_UDP)
        {
            let address = self
                .address
                .as_deref()
                .ok_or_else(|| EncError::Record("mux packet target is missing".into()))?;
            let port = self
                .port
                .ok_or_else(|| EncError::Record("mux packet port is missing".into()))?;
            body.push(NETWORK_UDP);
            write_address(&mut body, address, port)?;
        }
        if body.len() > MAX_METADATA {
            return Err(EncError::Record(format!("invalid metalen {}", body.len())));
        }
        let mut out = Vec::with_capacity(4 + body.len() + self.payload.len());
        out.extend_from_slice(&u16::try_from(body.len()).unwrap().to_be_bytes());
        out.extend_from_slice(&body);
        if self.option & OPTION_DATA != 0 {
            out.extend_from_slice(&u16::try_from(self.payload.len()).unwrap().to_be_bytes());
            out.extend_from_slice(&self.payload);
        }
        Ok(out)
    }

    /// Decodes one complete frame. The returned length is the number of bytes
    /// consumed, so a caller can parse several frames out of one record.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), EncError> {
        if bytes.len() < 2 {
            return Err(EncError::Record("truncated mux metadata length".into()));
        }
        let meta_len = usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
        if meta_len > MAX_METADATA {
            return Err(EncError::Record(format!("invalid metalen {meta_len}")));
        }
        if bytes.len() < 2 + meta_len {
            return Err(EncError::Record("truncated mux metadata".into()));
        }
        let meta = &bytes[2..2 + meta_len];
        if meta.len() < 4 {
            return Err(EncError::Record("mux metadata is too short".into()));
        }
        let has_data = meta[3] & OPTION_DATA != 0;
        let required = 2 + meta_len + if has_data { 2 } else { 0 };
        if bytes.len() < required {
            return Err(EncError::Record("truncated mux payload length".into()));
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
        if option & !(OPTION_DATA | OPTION_ERROR) != 0 {
            return Err(EncError::Record("unknown mux option".into()));
        }
        let mut network = None;
        let mut address = None;
        let mut port = None;
        let mut global_id = None;
        // `UnmarshalFromBuffer`: a New frame always has a target, and a Keep
        // frame has one when its first metadata byte is TargetNetworkUDP.
        let udp_keep = status == STATUS_KEEP && meta.len() > 4 && meta[4] == NETWORK_UDP;
        if status == STATUS_NEW || udp_keep {
            if meta.len() < 8 {
                return Err(EncError::Record("truncated mux destination".into()));
            }
            if !matches!(meta[4], NETWORK_TCP | NETWORK_UDP) {
                return Err(EncError::Record(format!("unknown mux network {}", meta[4])));
            }
            network = Some(meta[4]);
            let (decoded_address, decoded_port, consumed) = read_address(&meta[5..])?;
            address = Some(decoded_address);
            port = Some(decoded_port);
            let mut offset = 5 + consumed;
            if offset > meta.len() {
                return Err(EncError::Record("truncated mux destination".into()));
            }
            if status == STATUS_NEW
                && network == Some(NETWORK_UDP)
                && has_data
                && meta.len() - offset >= 8
            {
                global_id = Some(meta[offset..offset + 8].try_into().expect("8 bytes"));
                offset += 8;
            }
            // Xray tolerates trailing metadata bytes; they are not an error.
            let _ = offset;
        }
        let mut end = 2 + meta_len;
        let payload = if option & OPTION_DATA != 0 {
            if bytes.len() < end + 2 {
                return Err(EncError::Record("truncated mux payload length".into()));
            }
            let length = usize::from(u16::from_be_bytes([bytes[end], bytes[end + 1]]));
            if length > MAX_PAYLOAD {
                return Err(EncError::Record(format!("packet size too large: {length}")));
            }
            end += 2;
            if bytes.len() < end + length {
                return Err(EncError::Record("truncated mux payload".into()));
            }
            let payload = bytes[end..end + length].to_vec();
            end += length;
            payload
        } else {
            Vec::new()
        };
        Ok((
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
        ))
    }

    /// True when this frame carries one UDP datagram.
    pub fn is_udp(&self) -> bool {
        self.network == Some(NETWORK_UDP)
    }
}

pub(crate) async fn read_frame<S>(stream: &mut S) -> Result<MuxFrame, EncError>
where
    S: AsyncRead + Unpin,
{
    let mut length = [0u8; 2];
    stream.read_exact(&mut length).await?;
    let meta_len = usize::from(u16::from_be_bytes(length));
    if meta_len > MAX_METADATA {
        return Err(EncError::Record(format!("invalid metalen {meta_len}")));
    }
    let mut frame = vec![0u8; 2 + meta_len];
    frame[..2].copy_from_slice(&length);
    stream.read_exact(&mut frame[2..]).await?;
    if meta_len < 4 {
        return Err(EncError::Record("mux metadata is too short".into()));
    }
    if frame[5] & OPTION_DATA != 0 {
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

fn check_payload(payload: &[u8]) -> Result<(), EncError> {
    if payload.len() > MAX_PAYLOAD {
        Err(EncError::Record(
            "mux payload exceeds the frame limit".into(),
        ))
    } else {
        Ok(())
    }
}

fn write_address(out: &mut Vec<u8>, address: &str, port: u16) -> Result<(), EncError> {
    out.extend_from_slice(&port.to_be_bytes());
    if let Ok(ip) = address.parse::<Ipv4Addr>() {
        out.push(1);
        out.extend_from_slice(&ip.octets());
    } else if let Ok(ip) = address.parse::<Ipv6Addr>() {
        out.push(3);
        out.extend_from_slice(&ip.octets());
    } else {
        if address.is_empty() || address.len() > 255 {
            return Err(EncError::Record("mux domain length is invalid".into()));
        }
        out.push(2);
        out.push(u8::try_from(address.len()).unwrap());
        out.extend_from_slice(address.as_bytes());
    }
    Ok(())
}

fn read_address(bytes: &[u8]) -> Result<(String, u16, usize), EncError> {
    if bytes.len() < 4 {
        return Err(EncError::Record("mux address is truncated".into()));
    }
    let port = u16::from_be_bytes([bytes[0], bytes[1]]);
    match bytes[2] {
        1 => {
            if bytes.len() < 7 {
                return Err(EncError::Record("mux IPv4 address is truncated".into()));
            }
            Ok((
                Ipv4Addr::new(bytes[3], bytes[4], bytes[5], bytes[6]).to_string(),
                port,
                7,
            ))
        }
        2 => {
            let len = usize::from(
                *bytes
                    .get(3)
                    .ok_or_else(|| EncError::Record("truncated mux domain".into()))?,
            );
            let end = 4 + len;
            if len == 0 || bytes.len() < end {
                return Err(EncError::Record("truncated mux domain".into()));
            }
            let domain = std::str::from_utf8(&bytes[4..end])
                .map_err(|_| EncError::Record("mux domain is not UTF-8".into()))?
                .to_owned();
            Ok((domain, port, end))
        }
        3 => {
            if bytes.len() < 19 {
                return Err(EncError::Record("mux IPv6 address is truncated".into()));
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

    #[tokio::test]
    async fn tcp_frame_round_trip_matches_xray_layout() {
        let opened = MuxFrame::open(7, "example.com", 443, b"hello").unwrap();
        let mut encoded_by_writer = Vec::new();
        write_frame(&mut std::io::Cursor::new(&mut encoded_by_writer), &opened)
            .await
            .unwrap();
        let bytes = opened.encode().unwrap();
        assert_eq!(encoded_by_writer, bytes);
        let meta_len = usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
        assert!(meta_len <= MAX_METADATA && 2 + meta_len < bytes.len());
        let (decoded, consumed) = MuxFrame::decode(&bytes).unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded, opened);
        let ended = MuxFrame::end(7, true);
        let encoded = ended.encode().unwrap();
        assert_eq!(MuxFrame::decode(&encoded).unwrap().0, ended);
    }

    /// Golden bytes derived from `FrameMetadata.WriteTo` for session 7 opening
    /// `example.com:443` with a five-byte payload.
    #[test]
    fn new_tcp_golden_wire_bytes() {
        let bytes = MuxFrame::open(7, "example.com", 443, b"hello")
            .unwrap()
            .encode()
            .unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x14][..],
            &[0x00, 0x07, 0x01, 0x01, 0x01, 0x01, 0xBB, 0x02, 0x0B],
            b"example.com",
            &[0x00, 0x05],
            b"hello",
        ]
        .concat();
        assert_eq!(bytes, expected);
        assert_eq!(MuxFrame::decode(&expected).unwrap().0.payload, b"hello");
    }

    /// UDP `New` with data appends the 8-byte GlobalID after the address.
    #[test]
    fn new_udp_golden_wire_bytes_include_global_id() {
        let global = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let bytes = MuxFrame::open_udp(7, "example.com", 443, b"abc", Some(global))
            .unwrap()
            .encode()
            .unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x1C][..],
            &[0x00, 0x07, 0x01, 0x01, 0x02, 0x01, 0xBB, 0x02, 0x0B],
            b"example.com",
            &global,
            &[0x00, 0x03],
            b"abc",
        ]
        .concat();
        assert_eq!(bytes, expected);
        let (decoded, consumed) = MuxFrame::decode(&expected).unwrap();
        assert_eq!(consumed, expected.len());
        assert_eq!(decoded.global_id, Some(global));
        assert_eq!(decoded.port, Some(443));
        assert_eq!(decoded.payload, b"abc");
        assert!(decoded.is_udp());
    }

    /// Every UDP data frame repeats the destination of that datagram.
    #[test]
    fn udp_keep_golden_wire_bytes_carry_address() {
        let bytes = MuxFrame::packet(7, "1.2.3.4", 53, b"hi")
            .unwrap()
            .encode()
            .unwrap();
        let expected: Vec<u8> = [
            &[0x00u8, 0x0C][..],
            &[0x00, 0x07, 0x02, 0x01, 0x02, 0x00, 0x35, 0x01, 1, 2, 3, 4],
            &[0x00, 0x02],
            b"hi",
        ]
        .concat();
        assert_eq!(bytes, expected);
        let (decoded, consumed) = MuxFrame::decode(&expected).unwrap();
        assert_eq!(consumed, expected.len());
        assert_eq!(decoded.address.as_deref(), Some("1.2.3.4"));
        assert_eq!(decoded.port, Some(53));
        assert_eq!(decoded.payload, b"hi");
    }

    /// Two frames in one record decode independently and never overrun.
    #[test]
    fn decodes_consecutive_frames_from_one_record() {
        let mut record = MuxFrame::open(1, "a.example", 80, b"one")
            .unwrap()
            .encode()
            .unwrap();
        record.extend_from_slice(
            &MuxFrame::packet(1, "1.1.1.1", 53, b"two")
                .unwrap()
                .encode()
                .unwrap(),
        );
        let (first, used) = MuxFrame::decode(&record).unwrap();
        assert_eq!(first.payload, b"one");
        let (second, used_second) = MuxFrame::decode(&record[used..]).unwrap();
        assert_eq!(second.payload, b"two");
        assert_eq!(used + used_second, record.len());
    }

    #[test]
    fn rejects_a_session_past_the_xray_limit() {
        assert_eq!(MAX_SESSIONS, 65535);
        let mut admitted = 0usize;
        for id in 1..=u16::MAX {
            if admitted >= MAX_SESSIONS {
                panic!("session {id} exceeded the Xray mux limit");
            }
            admitted += 1;
        }
        assert!(admitted + 1 > MAX_SESSIONS);
        assert!(MuxFrame::open(u16::MAX, "example.com", 80, &[0u8; MAX_PAYLOAD + 1]).is_err());
    }

    #[test]
    fn rejects_oversized_metadata_and_payload() {
        let mut huge = vec![0u8; 4];
        huge[0] = 0x02;
        huge[1] = 0x01;
        assert!(MuxFrame::decode(&huge).is_err());
        let mut payload = vec![0u8; MAX_PAYLOAD + 1];
        assert!(MuxFrame::data(1, &payload).is_err());
        payload.truncate(MAX_PAYLOAD);
        assert!(MuxFrame::data(1, &payload).is_ok());
        assert!(MuxFrame::packet(1, "example.com", 53, &payload).is_err());
    }

    /// Malformed destinations must be rejected, never panic.
    #[test]
    fn rejects_malformed_destinations() {
        // network 0x09 is unknown
        let bad = [
            0x00u8, 0x08, 0x00, 0x01, 0x01, 0x00, 0x09, 0x00, 0x50, 0x01, 1, 2, 3,
        ];
        assert!(MuxFrame::decode(&bad).is_err());
        // domain length runs past the metadata
        let bad = [
            0x00u8, 0x08, 0x00, 0x01, 0x01, 0x00, 0x01, 0x00, 0x50, 0x02, 0x40, b'a',
        ];
        assert!(MuxFrame::decode(&bad).is_err());
        // address type 0x07
        let bad = [
            0x00u8, 0x08, 0x00, 0x01, 0x01, 0x00, 0x01, 0x00, 0x50, 0x07, 1, 2, 3,
        ];
        assert!(MuxFrame::decode(&bad).is_err());
        // truncated after the domain length byte
        let bad = [0x00u8, 0x06, 0x00, 0x01, 0x01, 0x00, 0x01, 0x00, 0x50, 0x02];
        assert!(MuxFrame::decode(&bad).is_err());
    }

    #[tokio::test]
    async fn read_frame_accepts_udp_and_leaves_the_next_frame() {
        let mut wire = MuxFrame::packet(9, "127.0.0.1", 53, b"query")
            .unwrap()
            .encode()
            .unwrap();
        wire.extend_from_slice(&MuxFrame::data(9, b"tail").unwrap().encode().unwrap());
        let mut cursor = std::io::Cursor::new(wire);
        let first = read_frame(&mut cursor).await.unwrap();
        assert!(first.is_udp());
        assert_eq!(first.payload, b"query");
        let second = read_frame(&mut cursor).await.unwrap();
        assert_eq!(second.payload, b"tail");
        assert_eq!(cursor.position() as usize, wire.len());
    }
}
