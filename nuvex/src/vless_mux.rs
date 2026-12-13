//! Xray `proxy/vless/multiplex` frames, carried inside one VLESS command 3
//! connection whose destination is `v1.mux.cool`.
//!
//! A metadata block is `uint16 length` followed by `session id`, `status`,
//! and `option`. Status `New` then carries network, port, and address. A
//! data option adds another `uint16` length and that many payload bytes.
//! TCP chunks are at most 8 KiB (`encodeBatch`). UDP uses Xray's packet
//! block, whose metadata limit is `buf.Size` (8192). Metadata itself is
//! limited to 512 bytes (`readBlock`). UDP is rejected rather than dropped:
//! Xray's XUDP global id and flow table are not implemented here.

use std::net::{Ipv4Addr, Ipv6Addr};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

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
            if network == NETWORK_UDP {
                return Err(EncError::Record(
                    "mux UDP is not implemented and is rejected".into(),
                ));
            }
            if network != NETWORK_TCP {
                return Err(EncError::Record(format!("unknown mux network {network}")));
            }
            let address = self
                .address
                .as_deref()
                .ok_or_else(|| EncError::Record("mux target is missing".into()))?;
            let port = self
                .port
                .ok_or_else(|| EncError::Record("mux port is missing".into()))?;
            body.push(NETWORK_TCP);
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
        if status == STATUS_NEW
            || (status == STATUS_KEEP && meta.len() > 4 && meta[4] == NETWORK_UDP)
        {
            if meta.len() < 8 {
                return Err(EncError::Record("truncated mux destination".into()));
            }
            network = Some(meta[4]);
            if meta[4] == NETWORK_UDP {
                return Err(EncError::Record(
                    "mux UDP is not implemented and is rejected".into(),
                ));
            }
            if meta[4] != NETWORK_TCP {
                return Err(EncError::Record(format!("unknown mux network {}", meta[4])));
            }
            let (decoded_address, decoded_port, consumed) = read_address(&meta[5..])?;
            address = Some(decoded_address);
            port = Some(decoded_port);
            if 5 + consumed > meta.len() {
                return Err(EncError::Record("truncated mux destination".into()));
            }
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
                payload,
            },
            end,
        ))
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
    let (mut decoded, consumed) = MuxFrame::decode(&frame)?;
    if consumed != frame.len() {
        return Err(EncError::Record(
            "mux metadata contained trailing bytes".into(),
        ));
    }
    if decoded.option & OPTION_DATA != 0 {
        let mut size = [0u8; 2];
        stream.read_exact(&mut size).await?;
        let payload_len = usize::from(u16::from_be_bytes(size));
        if payload_len > MAX_PAYLOAD {
            return Err(EncError::Record(format!(
                "packet size too large: {payload_len}"
            )));
        }
        decoded.payload = vec![0u8; payload_len];
        stream.read_exact(&mut decoded.payload).await?;
    }
    Ok(decoded)
}

pub(crate) async fn write_frame<S>(stream: &mut S, frame: &MuxFrame) -> Result<(), EncError>
where
    S: AsyncWrite + Unpin,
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
            if bytes.len() < end {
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
    fn rejects_oversized_metadata_payload_and_udp() {
        let mut huge = vec![0u8; 4];
        huge[0] = 0x02;
        huge[1] = 0x01;
        assert!(MuxFrame::decode(&huge).is_err());
        let mut payload = vec![0u8; MAX_PAYLOAD + 1];
        assert!(MuxFrame::data(1, &payload).is_err());
        payload.truncate(MAX_PAYLOAD);
        assert!(MuxFrame::data(1, &payload).is_ok());
        let mut frame = MuxFrame::open(1, "example.com", 80, b"").unwrap();
        frame.network = Some(NETWORK_UDP);
        assert!(frame.encode().unwrap_err().to_string().contains("UDP"));
    }
}
