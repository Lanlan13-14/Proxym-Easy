//! Xray-compatible WebSocket transport for a VLESS Encryption record stream.
//!
//! Xray dials the WebSocket first (`transport/internet/websocket`) and then runs
//! `encryption.ClientInstance/ServerInstance.Handshake` on the resulting
//! `net.Conn`. Binary WebSocket messages therefore carry the unchanged encrypted
//! record bytes. This is not a second VLESS header and it is not WSS/TLS.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use base64::Engine as _;
use rand::RngCore;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_CONTROL: usize = 125;
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const MAX_HEADERS: usize = 16 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WsRequest {
    pub path: String,
    pub host: String,
    pub key: String,
}

pub fn websocket_accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + GUID.len());
    input.extend_from_slice(client_key.as_bytes());
    input.extend_from_slice(GUID);
    base64::engine::general_purpose::STANDARD.encode(sha1_digest(&input))
}

pub fn client_key() -> String {
    let mut raw = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut raw);
    base64::engine::general_purpose::STANDARD.encode(raw)
}

pub fn client_handshake(request: &WsRequest) -> Vec<u8> {
    format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        request.path, request.host, request.key
    )
    .into_bytes()
}

pub fn parse_client_handshake(bytes: &[u8]) -> Result<WsRequest, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "WebSocket request is not UTF-8")?;
    let (head, rest) = text
        .split_once("\r\n\r\n")
        .ok_or("truncated WebSocket request")?;
    if !rest.is_empty() {
        return Err("bytes followed the WebSocket request".into());
    }
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or("").split(' ');
    let (method, path, version) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or("").to_owned(),
        parts.next().unwrap_or(""),
    );
    if method != "GET" || version != "HTTP/1.1" || !path.starts_with('/') || parts.next().is_some()
    {
        return Err("invalid WebSocket request line".into());
    }
    let mut host = None;
    let mut key = None;
    let mut upgrade = false;
    let mut connection = false;
    let mut version_ok = false;
    for line in lines {
        let (name, value) = split_header(line)?;
        match name.as_str() {
            "host" => host = Some(value.to_owned()),
            "upgrade" => upgrade = value.eq_ignore_ascii_case("websocket"),
            "connection" => connection = has_token(value, "upgrade"),
            "sec-websocket-key" => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(value)
                    .map_err(|_| "invalid WebSocket key")?;
                if decoded.len() != 16 {
                    return Err("WebSocket key must encode 16 bytes".into());
                }
                key = Some(value.to_owned());
            }
            "sec-websocket-version" => version_ok = value == "13",
            _ => {}
        }
    }
    if !upgrade || !connection || !version_ok {
        return Err("WebSocket upgrade headers are incomplete".into());
    }
    Ok(WsRequest {
        path,
        host: host.ok_or("WebSocket host is required")?,
        key: key.ok_or("WebSocket key is required")?,
    })
}

pub fn accept_handshake(client_key: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        websocket_accept_key(client_key)
    )
    .into_bytes()
}

pub fn parse_accept_handshake(bytes: &[u8], client_key: &str) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "WebSocket response is not UTF-8")?;
    let (head, rest) = text
        .split_once("\r\n\r\n")
        .ok_or("truncated WebSocket response")?;
    if !rest.is_empty() {
        return Err("bytes followed the WebSocket response".into());
    }
    let mut lines = head.split("\r\n");
    if lines.next() != Some("HTTP/1.1 101 Switching Protocols") {
        return Err("WebSocket upgrade was rejected".into());
    }
    let mut accept = None;
    let mut upgrade = false;
    let mut connection = false;
    for line in lines {
        let (name, value) = split_header(line)?;
        match name.as_str() {
            "upgrade" => upgrade = value.eq_ignore_ascii_case("websocket"),
            "connection" => connection = has_token(value, "upgrade"),
            "sec-websocket-accept" => accept = Some(value.to_owned()),
            _ => {}
        }
    }
    if !upgrade || !connection || accept.as_deref() != Some(&websocket_accept_key(client_key)) {
        return Err("WebSocket accept headers are invalid".into());
    }
    Ok(())
}

pub fn encode_frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Result<Vec<u8>, String> {
    if opcode > 0x0f || (opcode >= 0x8 && payload.len() > MAX_CONTROL) {
        return Err("invalid WebSocket frame".into());
    }
    let mut out = Vec::with_capacity(14 + payload.len());
    out.push(0x80 | opcode);
    let masked = u8::from(mask.is_some()) << 7;
    if payload.len() < 126 {
        out.push(masked | u8::try_from(payload.len()).unwrap());
    } else if payload.len() <= usize::from(u16::MAX) {
        out.push(masked | 126);
        out.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
    } else {
        out.push(masked | 127);
        out.extend_from_slice(&u64::try_from(payload.len()).unwrap().to_be_bytes());
    }
    if let Some(mask) = mask {
        out.extend_from_slice(&mask);
        out.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
    } else {
        out.extend_from_slice(payload);
    }
    Ok(out)
}

pub struct WsStream<S> {
    stream: S,
    mask_output: bool,
    incoming: Vec<u8>,
    incoming_pos: usize,
    message: Vec<u8>,
    pending: Vec<u8>,
    pending_pos: usize,
    fragment: Option<u8>,
    write_buffer: Vec<u8>,
    failed: Option<String>,
    closing: bool,
}

impl<S> WsStream<S> {
    pub fn new(stream: S, mask_output: bool) -> Self {
        Self {
            stream,
            mask_output,
            incoming: Vec::new(),
            incoming_pos: 0,
            message: Vec::new(),
            pending: Vec::new(),
            pending_pos: 0,
            fragment: None,
            write_buffer: Vec::new(),
            failed: None,
            closing: false,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsStream<S> {
    pub async fn client_connect(mut stream: S, path: &str, host: &str) -> Result<Self, String> {
        let key = client_key();
        stream
            .write_all(&client_handshake(&WsRequest {
                path: path.to_owned(),
                host: host.to_owned(),
                key: key.clone(),
            }))
            .await
            .map_err(|error| error.to_string())?;
        let response = read_headers(&mut stream).await?;
        parse_accept_handshake(&response, &key)?;
        Ok(Self::new(stream, true))
    }

    pub async fn server_accept(mut stream: S, expected_path: &str) -> Result<Self, String> {
        let parsed = parse_client_handshake(&read_headers(&mut stream).await?)?;
        if parsed.path != expected_path {
            return Err("WebSocket path rejected".into());
        }
        stream
            .write_all(&accept_handshake(&parsed.key))
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self::new(stream, false))
    }

    fn queue_binary(&mut self, bytes: &[u8]) -> Result<(), String> {
        let mask = self.mask_output.then(|| {
            let mut value = [0u8; 4];
            rand::thread_rng().fill_bytes(&mut value);
            value
        });
        self.write_buffer
            .extend_from_slice(&encode_frame(0x2, bytes, mask)?);
        Ok(())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for WsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = output.filled().len();
        loop {
            let this = self.as_mut().get_mut();
            if output.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            if let Some(error) = &this.failed {
                return Poll::Ready(Err(io::Error::other(error.clone())));
            }
            if this.pending_pos < this.pending.len() {
                let count = (this.pending.len() - this.pending_pos).min(output.remaining());
                output.put_slice(&this.pending[this.pending_pos..this.pending_pos + count]);
                this.pending_pos += count;
                if this.pending_pos == this.pending.len() {
                    this.pending.clear();
                    this.pending_pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            match self.as_mut().poll_next_message(context) {
                Poll::Pending if output.filled().len() == start => return Poll::Pending,
                Poll::Pending => return Poll::Ready(Ok(())),
                Poll::Ready(Ok(None)) => return Poll::Ready(Ok(())),
                Poll::Ready(Ok(Some(message))) => {
                    self.as_mut().get_mut().pending = message;
                }
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for WsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.closing {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "WebSocket is closing",
            )));
        }
        if !self.write_buffer.is_empty() {
            match self.as_mut().poll_flush(context) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let count = bytes.len().min(16 * 1024);
        if let Err(error) = self.as_mut().get_mut().queue_binary(&bytes[..count]) {
            return Poll::Ready(Err(io::Error::other(error)));
        }
        // Once accepted, report these bytes exactly once even if the socket
        // is blocked. Flush is retried before accepting the next chunk.
        match self.as_mut().poll_flush(context) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            _ => Poll::Ready(Ok(count)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while !this.write_buffer.is_empty() {
            match Pin::new(&mut this.stream).poll_write(context, &this.write_buffer) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "WebSocket write closed",
                    )))
                }
                Poll::Ready(Ok(count)) => this.write_buffer.drain(..count),
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            };
        }
        Pin::new(&mut this.stream).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.closing {
            this.queue_control(0x8, &[]).map_err(io::Error::other)?;
            this.closing = true;
        }
        match Pin::new(&mut *this).poll_flush(context) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.stream).poll_shutdown(context),
            other => other,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsStream<S> {
    fn poll_next_message(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<io::Result<Option<Vec<u8>>>> {
        loop {
            if !self.write_buffer.is_empty() {
                match self.as_mut().poll_flush(context) {
                    Poll::Ready(Ok(())) => {}
                    other => return other.map_ok(|()| None),
                }
            }
            let this = self.as_mut().get_mut();
            if this.incoming_pos == this.incoming.len() {
                let mut buffer = [0u8; 8192];
                let mut read = ReadBuf::new(&mut buffer);
                match Pin::new(&mut this.stream).poll_read(context, &mut read) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(())) if read.filled().is_empty() => {
                        return Poll::Ready(Ok(None))
                    }
                    Poll::Ready(Ok(())) => {
                        this.incoming.extend_from_slice(read.filled());
                    }
                }
            }
            let available = &this.incoming[this.incoming_pos..];
            let Some((header_len, payload_len, masked)) = (match frame_lengths(available) {
                Ok(value) => value,
                Err(error) => {
                    this.failed = Some(error.clone());
                    return Poll::Ready(Err(io::Error::other(error)));
                }
            }) else {
                let mut buffer = [0u8; 8192];
                let mut read = ReadBuf::new(&mut buffer);
                match Pin::new(&mut this.stream).poll_read(context, &mut read) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(())) if read.filled().is_empty() => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated WebSocket header",
                        )))
                    }
                    Poll::Ready(Ok(())) => this.incoming.extend_from_slice(read.filled()),
                }
                continue;
            };
            if available.len() < header_len + payload_len {
                let mut buffer = [0u8; 8192];
                let mut read = ReadBuf::new(&mut buffer);
                match Pin::new(&mut this.stream).poll_read(context, &mut read) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(())) if read.filled().is_empty() => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated WebSocket frame",
                        )))
                    }
                    Poll::Ready(Ok(())) => this.incoming.extend_from_slice(read.filled()),
                }
                continue;
            }
            if masked == this.mask_output {
                return self.fail_poll("WebSocket peer used the wrong masking direction");
            }
            let start = this.incoming_pos;
            this.incoming_pos += header_len + payload_len;
            let frame = this.incoming[start..this.incoming_pos].to_vec();
            if this.incoming_pos == this.incoming.len() {
                this.incoming.clear();
                this.incoming_pos = 0;
            }
            let opcode = frame[0] & 0x0f;
            let fin = frame[0] & 0x80 != 0;
            let payload = match payload_bytes(&frame, header_len, payload_len, masked) {
                Ok(value) => value,
                Err(error) => return Poll::Ready(Err(io::Error::other(error))),
            };
            match opcode {
                0x8 => return Poll::Ready(Ok(None)),
                0x9 => {
                    if let Err(error) = self.as_mut().get_mut().queue_control(0xA, &payload) {
                        return Poll::Ready(Err(io::Error::other(error)));
                    }
                }
                0xA => {}
                0x1 => return self.fail_poll("text WebSocket frames are rejected"),
                0x0 | 0x2 => {
                    if (opcode == 0 && this.fragment.is_none())
                        || (opcode == 2 && this.fragment.is_some())
                    {
                        return self.fail_poll("invalid WebSocket fragmentation");
                    }
                    if this.message.len() + payload.len() > MAX_MESSAGE {
                        return self.fail_poll("WebSocket message exceeds limit");
                    }
                    this.message.extend_from_slice(&payload);
                    this.fragment = Some(if opcode == 0 {
                        this.fragment.unwrap()
                    } else {
                        2
                    });
                    if fin {
                        this.fragment = None;
                        return Poll::Ready(Ok(Some(std::mem::take(&mut this.message))));
                    }
                }
                _ => return self.fail_poll("unsupported WebSocket opcode"),
            }
        }
    }

    fn queue_control(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mask = self.mask_output.then(|| {
            let mut value = [0u8; 4];
            rand::thread_rng().fill_bytes(&mut value);
            value
        });
        self.write_buffer
            .extend_from_slice(&encode_frame(opcode, payload, mask)?);
        Ok(())
    }

    fn fail_poll<T>(self: Pin<&mut Self>, message: &str) -> Poll<io::Result<T>> {
        self.get_mut().failed = Some(message.to_owned());
        Poll::Ready(Err(io::Error::other(message)))
    }
}

fn frame_lengths(bytes: &[u8]) -> Result<Option<(usize, usize, bool)>, String> {
    if bytes.len() < 2 {
        return Ok(None);
    }
    if bytes[0] & 0x70 != 0 {
        return Err("WebSocket RSV bits are not supported".into());
    }
    let masked = bytes[1] & 0x80 != 0;
    let (length, header) = match bytes[1] & 0x7f {
        126 if bytes.len() < 4 => return Ok(None),
        126 => (
            usize::from(u16::from_be_bytes(bytes[2..4].try_into().unwrap())),
            4,
        ),
        127 if bytes.len() < 10 => return Ok(None),
        127 => {
            let value = u64::from_be_bytes(bytes[2..10].try_into().unwrap());
            if value > MAX_MESSAGE as u64 {
                return Err("WebSocket frame exceeds limit".into());
            }
            (usize::try_from(value).unwrap(), 10)
        }
        length => (usize::from(length), 2),
    };
    Ok(Some((header + usize::from(masked) * 4, length, masked)))
}

fn payload_bytes(
    frame: &[u8],
    header: usize,
    length: usize,
    masked: bool,
) -> Result<Vec<u8>, String> {
    let payload = frame
        .get(header..header + length)
        .ok_or("truncated WebSocket payload")?;
    if !masked {
        return Ok(payload.to_vec());
    }
    let mask: [u8; 4] = frame[header - 4..header].try_into().unwrap();
    Ok(payload
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ mask[index % 4])
        .collect())
}

async fn read_headers<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    while !out.ends_with(b"\r\n\r\n") {
        if out.len() >= MAX_HEADERS {
            return Err("WebSocket headers exceed limit".into());
        }
        if stream
            .read(&mut byte)
            .await
            .map_err(|error| error.to_string())?
            == 0
        {
            return Err("connection closed during WebSocket handshake".into());
        }
        out.push(byte[0]);
    }
    Ok(out)
}

fn split_header(line: &str) -> Result<(String, &str), String> {
    let (name, value) = line.split_once(':').ok_or("malformed WebSocket header")?;
    Ok((name.trim().to_ascii_lowercase(), value.trim()))
}

fn has_token(value: &str, expected: &str) -> bool {
    value
        .to_ascii_lowercase()
        .split(',')
        .any(|item| item.trim() == expected)
}

fn sha1_digest(bytes: &[u8]) -> [u8; 20] {
    use sha1::{Digest, Sha1};
    Sha1::digest(bytes).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xray_style_upgrade_and_masked_record_round_trip() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let request = client_handshake(&WsRequest {
            path: "/vless".into(),
            host: "example.com".into(),
            key: key.into(),
        });
        assert_eq!(parse_client_handshake(&request).unwrap().path, "/vless");
        parse_accept_handshake(&accept_handshake(key), key).unwrap();
        assert_eq!(websocket_accept_key(key), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        let frame = encode_frame(0x2, b"enc-record", Some([9, 8, 7, 6])).unwrap();
        let (header, length, masked) = frame_lengths(&frame).unwrap().unwrap();
        assert!(masked);
        assert_eq!(
            payload_bytes(&frame, header, length, true).unwrap(),
            b"enc-record"
        );
    }

    #[test]
    fn rejects_non_upgrade_and_reserved_bits() {
        assert!(parse_client_handshake(b"GET / HTTP/1.0\r\n\r\n").is_err());
        assert!(frame_lengths(&[0xF2, 0x00]).is_err());
    }
}
