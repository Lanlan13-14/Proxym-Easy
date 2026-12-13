//! TLS in front of a VLESS TCP or WebSocket stream.
//!
//! Stack order follows Xray `transport/internet/websocket/hub.go` and
//! `dialer.go`: accept or dial TCP, finish TLS, then run the WebSocket
//! upgrade. A failed handshake closes the socket. There is no plaintext
//! fallback and no `allowInsecure` switch. Xray can skip verification
//! (`transport/internet/tls/config.go`, `InsecureSkipVerify`); Nuvex does not.
//!
//! ALPN and versions follow `Config.GetTLSConfig` and the WebSocket dialer:
//! a server advertises `h2` and `http/1.1` when `alpn` is omitted, a
//! WebSocket client offers only `http/1.1` (`WithNextProto("http/1.1")`), and
//! a raw TCP client uses the same `h2`, `http/1.1` default. An explicit
//! `alpn` list replaces that default on either side. Empty `min_version` /
//! `max_version` leave rustls at TLS 1.2–1.3, matching Go's unset
//! `MinVersion` / `MaxVersion`. The dial deadline is Xray's WebSocket
//! `HandshakeTimeout` of 8 seconds.

use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{timeout, Duration};

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);

const DEFAULT_ALPN: &[&[u8]] = &[b"h2", b"http/1.1"];
const WEBSOCKET_ALPN: &[&[u8]] = &[b"http/1.1"];

pub struct TlsStream<S> {
    stream: S,
    state: State,
    plaintext: Vec<u8>,
    plaintext_pos: usize,
    outbound: Vec<u8>,
    failed: Option<io::Error>,
}

enum State {
    Client(ClientConnection),
    Server(ServerConnection),
}

impl<S> TlsStream<S> {
    fn new_client(stream: S, connection: ClientConnection) -> Self {
        Self::from_state(stream, State::Client(connection))
    }

    fn new_server(stream: S, connection: ServerConnection) -> Self {
        Self::from_state(stream, State::Server(connection))
    }

    fn from_state(stream: S, state: State) -> Self {
        Self {
            stream,
            state,
            plaintext: Vec::new(),
            plaintext_pos: 0,
            outbound: Vec::new(),
            failed: None,
        }
    }
}

impl State {
    fn is_handshaking(&self) -> bool {
        match self {
            Self::Client(connection) => connection.is_handshaking(),
            Self::Server(connection) => connection.is_handshaking(),
        }
    }

    fn wants_read(&self) -> bool {
        match self {
            Self::Client(connection) => connection.wants_read(),
            Self::Server(connection) => connection.wants_read(),
        }
    }

    fn wants_write(&self) -> bool {
        match self {
            Self::Client(connection) => connection.wants_write(),
            Self::Server(connection) => connection.wants_write(),
        }
    }

    fn write_tls(&mut self, writer: &mut dyn Write) -> io::Result<usize> {
        match self {
            Self::Client(connection) => connection.write_tls(writer),
            Self::Server(connection) => connection.write_tls(writer),
        }
    }

    fn read_tls(&mut self, reader: &mut dyn Read) -> io::Result<usize> {
        match self {
            Self::Client(connection) => connection.read_tls(reader),
            Self::Server(connection) => connection.read_tls(reader),
        }
    }

    fn process_new_packets(&mut self) -> Result<(), rustls::Error> {
        match self {
            Self::Client(connection) => connection.process_new_packets().map(|_| ()),
            Self::Server(connection) => connection.process_new_packets().map(|_| ()),
        }
    }

    fn reader(&mut self) -> rustls::Reader<'_> {
        match self {
            Self::Client(connection) => connection.reader(),
            Self::Server(connection) => connection.reader(),
        }
    }

    fn writer(&mut self) -> rustls::Writer<'_> {
        match self {
            Self::Client(connection) => connection.writer(),
            Self::Server(connection) => connection.writer(),
        }
    }
}

pub fn client_config(
    alpn: Option<&[String]>,
    websocket: bool,
) -> Result<Arc<ClientConfig>, String> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = encode_alpn(alpn, websocket)?;
    Ok(Arc::new(config))
}

pub fn server_config(
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    alpn: Option<&[String]>,
) -> Result<Arc<ServerConfig>, String> {
    if certificates.is_empty() {
        return Err("TLS certificate chain is empty".into());
    }
    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .map_err(|error| format!("invalid TLS certificate or private key: {error}"))?;
    config.alpn_protocols = encode_alpn(alpn, false)?;
    Ok(Arc::new(config))
}

pub fn load_certificate_chain(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let certificates = rustls_pemfile::certs(&mut &pem[..])
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("invalid certificate PEM: {error}"))?;
    if certificates.is_empty() {
        return Err("certificate PEM contains no certificate".into());
    }
    Ok(certificates)
}

pub fn load_private_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, String> {
    rustls_pemfile::private_key(&mut &pem[..])
        .map_err(|error| format!("invalid private key PEM: {error}"))?
        .ok_or_else(|| "private key PEM contains no supported key".into())
}

pub fn server_name(value: &str) -> Result<ServerName<'static>, String> {
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Ok(ServerName::IpAddress(ip.into()));
    }
    ServerName::try_from(value.to_owned())
        .map_err(|_| format!("TLS server_name {value:?} is not a DNS name or IP address"))
}

fn encode_alpn(alpn: Option<&[String]>, websocket: bool) -> Result<Vec<Vec<u8>>, String> {
    let values: Vec<Vec<u8>> = match alpn {
        Some(values) if !values.is_empty() => values
            .iter()
            .map(|value| value.as_bytes().to_vec())
            .collect(),
        Some(_) => return Err("tls.alpn must not be empty".into()),
        None if websocket => WEBSOCKET_ALPN.iter().map(|value| value.to_vec()).collect(),
        None => DEFAULT_ALPN.iter().map(|value| value.to_vec()).collect(),
    };
    if values
        .iter()
        .any(|value| value.is_empty() || value.len() > 255)
    {
        return Err("each tls.alpn value must be 1 to 255 bytes".into());
    }
    Ok(values)
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream<S> {
    pub async fn client_handshake(
        stream: S,
        config: Arc<ClientConfig>,
        name: ServerName<'static>,
    ) -> Result<Self, String> {
        let connection = ClientConnection::new(config, name)
            .map_err(|error| format!("TLS client configuration rejected: {error}"))?;
        let mut stream = Self::new_client(stream, connection);
        timeout(HANDSHAKE_TIMEOUT, stream.finish_handshake())
            .await
            .map_err(|_| "TLS handshake timed out".to_owned())?
            .map_err(|error| format!("TLS handshake failed: {error}"))?;
        Ok(stream)
    }

    pub async fn server_handshake(stream: S, config: Arc<ServerConfig>) -> Result<Self, String> {
        let connection = ServerConnection::new(config)
            .map_err(|error| format!("TLS server configuration rejected: {error}"))?;
        let mut stream = Self::new_server(stream, connection);
        timeout(HANDSHAKE_TIMEOUT, stream.finish_handshake())
            .await
            .map_err(|_| "TLS handshake timed out".to_owned())?
            .map_err(|error| format!("TLS handshake failed: {error}"))?;
        Ok(stream)
    }

    async fn finish_handshake(&mut self) -> io::Result<()> {
        std::future::poll_fn(|context| self.poll_until_handshake(context)).await
    }

    fn poll_until_handshake(&mut self, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if let Some(error) = self.failed.take() {
                return Poll::Ready(Err(error));
            }
            if !self.state.is_handshaking() {
                return Poll::Ready(Ok(()));
            }
            match self.poll_tls_io(context, false) {
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(())) => {}
            }
        }
    }

    fn poll_tls_io(&mut self, context: &mut Context<'_>, reading: bool) -> Poll<io::Result<()>> {
        loop {
            match self.flush_outbound(context) {
                Poll::Ready(Ok(())) => {}
                other => return other,
            }
            let mut wrote = false;
            while self.outbound.is_empty() && self.state.wants_write() {
                let mut buffer = vec![0u8; 16 * 1024];
                let written = {
                    let mut writer = CursorWriter {
                        buffer: &mut buffer,
                        position: 0,
                    };
                    if let Err(error) = self.state.write_tls(&mut writer) {
                        return Poll::Ready(Err(error));
                    }
                    writer.position
                };
                self.outbound.extend_from_slice(&buffer[..written]);
                match self.flush_outbound(context) {
                    Poll::Ready(Ok(())) => {}
                    other => return other,
                }
                wrote = true;
            }
            if !self.state.is_handshaking() {
                self.capture_plaintext();
            }
            if !self.state.wants_read() && !reading {
                return Poll::Ready(Ok(()));
            }
            let mut buffer = [0u8; 16 * 1024];
            let mut read = ReadBuf::new(&mut buffer);
            match Pin::new(&mut self.stream).poll_read(context, &mut read) {
                // A duplex peer can be waiting for the bytes just written.
                // Pending here only means "no ciphertext yet"; the waker is
                // still registered, so keep driving this side.
                Poll::Pending if wrote => continue,
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) if read.filled().is_empty() => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "TLS connection closed during handshake or record",
                    )))
                }
                Poll::Ready(Ok(())) => {
                    let filled = read.filled().to_vec();
                    if let Err(error) = self.state.read_tls(&mut io::Cursor::new(filled)) {
                        return Poll::Ready(Err(error));
                    }
                    if let Err(error) = self.state.process_new_packets() {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            error.to_string(),
                        )));
                    }
                    if !reading || self.plaintext_pos >= self.plaintext.len() {
                        continue;
                    }
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }

    fn flush_outbound(&mut self, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.outbound.is_empty() {
            match Pin::new(&mut self.stream).poll_write(context, &self.outbound) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "TLS connection closed while writing",
                    )))
                }
                Poll::Ready(Ok(count)) => {
                    self.outbound.drain(..count);
                }
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        Poll::Ready(Ok(()))
    }

    fn capture_plaintext(&mut self) {
        if self.plaintext_pos < self.plaintext.len() {
            return;
        }
        let mut buffer = [0u8; 16 * 1024];
        match self.state.reader().read(&mut buffer) {
            Ok(count) if count > 0 => {
                self.plaintext = buffer[..count].to_vec();
                self.plaintext_pos = 0;
            }
            _ => {}
        }
    }
}

struct CursorWriter<'a> {
    buffer: &'a mut [u8],
    position: usize,
}

impl Write for CursorWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let count = data.len().min(self.buffer.len() - self.position);
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "TLS ciphertext buffer is full",
            ));
        }
        let end = self.position + count;
        self.buffer[self.position..end].copy_from_slice(&data[..count]);
        self.position = end;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if let Some(error) = this.failed.as_ref() {
            return Poll::Ready(Err(clone_io(&error)));
        }
        if this.plaintext_pos >= this.plaintext.len() {
            let mut buffer = [0u8; 16 * 1024];
            match this.state.reader().read(&mut buffer) {
                Ok(0) => {}
                Ok(count) => {
                    this.plaintext = buffer[..count].to_vec();
                    this.plaintext_pos = 0;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    let stored = clone_io(&error);
                    let returned = clone_io(&stored);
                    this.failed = Some(stored);
                    return Poll::Ready(Err(returned));
                }
            }
        }
        if this.plaintext_pos < this.plaintext.len() {
            let count = (this.plaintext.len() - this.plaintext_pos).min(output.remaining());
            output.put_slice(&this.plaintext[this.plaintext_pos..this.plaintext_pos + count]);
            this.plaintext_pos += count;
            if this.plaintext_pos == this.plaintext.len() {
                this.plaintext.clear();
                this.plaintext_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        match this.poll_tls_io(context, true) {
            Poll::Ready(Ok(())) => {
                if this.plaintext_pos >= this.plaintext.len() && !this.state.is_handshaking() {
                    let mut buffer = [0u8; 16 * 1024];
                    match this.state.reader().read(&mut buffer) {
                        Ok(0) => return Poll::Ready(Ok(())),
                        Ok(count) => {
                            this.plaintext = buffer[..count].to_vec();
                            this.plaintext_pos = 0;
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            return Poll::Pending
                        }
                        Err(error) => return Poll::Ready(Err(error)),
                    }
                }
                if this.plaintext_pos < this.plaintext.len() {
                    let count = (this.plaintext.len() - this.plaintext_pos).min(output.remaining());
                    output
                        .put_slice(&this.plaintext[this.plaintext_pos..this.plaintext_pos + count]);
                    this.plaintext_pos += count;
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for TlsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.as_mut().get_mut();
        if let Some(error) = this.failed.as_ref() {
            return Poll::Ready(Err(clone_io(&error)));
        }
        match this.state.writer().write(bytes) {
            Ok(0) => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "TLS writer accepted no plaintext",
                )))
            }
            Ok(count) => {
                return match this.poll_tls_io(context, false) {
                    Poll::Ready(Ok(())) => Poll::Ready(Ok(count)),
                    Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                    Poll::Pending => Poll::Pending,
                };
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Poll::Ready(Err(error)),
        }
        match this.poll_tls_io(context, false) {
            Poll::Ready(Ok(())) => Poll::Pending,
            other => other.map_ok(|()| 0),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if let Err(error) = this.state.writer().flush() {
            if error.kind() != io::ErrorKind::WouldBlock {
                return Poll::Ready(Err(error));
            }
        }
        match this.poll_tls_io(context, false) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.stream).poll_flush(context),
            other => other,
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        let _ = this.state.writer().write(&[]);
        match this.poll_tls_io(context, false) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.stream).poll_shutdown(context),
            other => other,
        }
    }
}

fn clone_io(error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn websocket_over_tls_round_trips_a_record() {
        let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert_pem = certificate.cert.pem().into_bytes();
        let key_pem = certificate.key_pair.serialize_pem().into_bytes();
        let certificates = load_certificate_chain(&cert_pem).unwrap();
        let key = load_private_key(&key_pem).unwrap();
        let server_config = server_config(certificates.clone(), key, None).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificates[0].clone()).unwrap();
        let mut client = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.alpn_protocols = vec![b"http/1.1".to_vec()];
        let client_config = Arc::new(client);
        let (client_socket, server) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let tls = TlsStream::server_handshake(server, server_config)
                .await
                .unwrap();
            let mut ws = crate::vless_ws::WsStream::server_accept(tls, "/vless")
                .await
                .unwrap();
            let mut buffer = [0u8; 16];
            let count = ws.read(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..count], b"enc-record");
            ws.write_all(b"pong").await.unwrap();
        });
        let name = server_name("localhost").unwrap();
        let result = timeout(HANDSHAKE_TIMEOUT, async move {
            // Both ends of a duplex must be polled together; awaiting the
            // client handshake alone leaves the server unable to answer.
            let mut handshake = std::pin::pin!(TlsStream::client_handshake(
                client_socket,
                client_config,
                name,
            ));
            let tls = std::future::poll_fn(|context| {
                if let Poll::Ready(joined) = std::pin::Pin::new(&mut server_task).poll(context) {
                    return Poll::Ready(Err(match joined {
                        Ok(()) => "server finished before the client handshake".to_owned(),
                        Err(error) => format!("server task failed: {error}"),
                    }));
                }
                handshake.as_mut().poll(context).map_err(|error| error)
            })
            .await?;
            let mut ws =
                crate::vless_ws::WsStream::client_connect(tls, "/vless", "localhost").await?;
            ws.write_all(b"enc-record")
                .await
                .map_err(|error| error.to_string())?;
            let mut buffer = [0u8; 16];
            let count = ws
                .read(&mut buffer)
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>((count, buffer))
        })
        .await
        .expect("wss round trip timed out")
        .unwrap();
        assert_eq!(&result.1[..result.0], b"pong");
        server_task.await.unwrap();
    }
}
