//! TLS runs before WebSocket and before the VLESS Encryption handshake.
//! Async record I/O, backpressure and close_notify are provided by tokio-rustls.

use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ServerConfig};
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{timeout, Duration};

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const DEFAULT_ALPN: &[&[u8]] = &[b"h2", b"http/1.1"];
const WEBSOCKET_ALPN: &[&[u8]] = &[b"http/1.1"];

pub struct TlsStream<S>(tokio_rustls::TlsStream<S>);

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
        let stream = timeout(
            HANDSHAKE_TIMEOUT,
            tokio_rustls::TlsConnector::from(config).connect(name, stream),
        )
        .await
        .map_err(|_| "TLS handshake timed out".to_owned())?
        .map_err(|error| format!("TLS handshake failed: {error}"))?;
        Ok(Self(tokio_rustls::TlsStream::Client(stream)))
    }

    pub async fn server_handshake(stream: S, config: Arc<ServerConfig>) -> Result<Self, String> {
        let stream = timeout(
            HANDSHAKE_TIMEOUT,
            tokio_rustls::TlsAcceptor::from(config).accept(stream),
        )
        .await
        .map_err(|_| "TLS handshake timed out".to_owned())?
        .map_err(|error| format!("TLS handshake failed: {error}"))?;
        Ok(Self(tokio_rustls::TlsStream::Server(stream)))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TlsStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}
impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for TlsStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let client_future = async move {
            let tls = TlsStream::client_handshake(client_socket, client_config, name).await?;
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
        };
        let (client_result, server_result) = timeout(HANDSHAKE_TIMEOUT, async {
            tokio::join!(client_future, server_task)
        })
        .await
        .expect("wss round trip timed out");
        let result = client_result.unwrap();
        server_result.unwrap();
        assert_eq!(&result.1[..result.0], b"pong");
    }

    #[tokio::test]
    async fn client_rejects_a_certificate_signed_by_another_key() {
        let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert_pem = certificate.cert.pem().into_bytes();
        let key_pem = certificate.key_pair.serialize_pem().into_bytes();
        let certificates = load_certificate_chain(&cert_pem).unwrap();
        let key = load_private_key(&key_pem).unwrap();
        let server_config = server_config(certificates.clone(), key, None).unwrap();
        // A root store that does not contain the server certificate.
        let mut roots = rustls::RootCertStore::empty();
        let other = rcgen::generate_simple_self_signed(vec!["other".into()]).unwrap();
        let other_cert = load_certificate_chain(&other.cert.pem().into_bytes()).unwrap();
        roots.add(other_cert[0].clone()).unwrap();
        let mut client = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.alpn_protocols = vec![b"http/1.1".to_vec()];
        let client_config = Arc::new(client);
        let (client_socket, server) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let _ = TlsStream::server_handshake(server, server_config).await;
        });
        let name = server_name("localhost").unwrap();
        let result = TlsStream::client_handshake(client_socket, client_config, name).await;
        assert!(result.is_err(), "an untrusted certificate must be rejected");
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, server_task).await;
    }

    #[tokio::test]
    async fn client_rejects_a_certificate_for_the_wrong_name() {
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
            let _ = TlsStream::server_handshake(server, server_config).await;
        });
        // The certificate is valid for localhost, not for example.com.
        let name = server_name("example.com").unwrap();
        let result = TlsStream::client_handshake(client_socket, client_config, name).await;
        assert!(result.is_err(), "a name mismatch must be rejected");
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, server_task).await;
    }

    #[test]
    fn alpn_and_server_name_are_validated() {
        assert!(client_config(Some(&[]), false).is_err());
        assert!(client_config(Some(&["".to_owned()]), false).is_err());
        let too_long = "a".repeat(256);
        assert!(client_config(Some(&[too_long]), false).is_err());
        assert!(client_config(Some(&["h2".to_owned()]), false).is_ok());
        assert!(server_name("").is_err());
        assert!(server_name("not a name").is_err());
        assert!(server_name("127.0.0.1").is_ok());
        assert!(server_name("::1").is_ok());
    }

    #[test]
    fn server_rejects_an_empty_certificate_chain() {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".into()])
            .unwrap()
            .key_pair
            .serialize_pem()
            .into_bytes();
        let key = load_private_key(&key).unwrap();
        assert!(server_config(Vec::new(), key, None).is_err());
    }
}
