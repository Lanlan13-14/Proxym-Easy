pub mod blake3_raw;
pub mod config;
pub mod dns;
pub mod dns_server;
pub mod hysteria2;
pub mod protocol_runtime;
pub mod router;
pub mod rule_set;
pub mod rule_sources;
pub mod shadowsocks;
pub mod socks5;
pub mod tui;
mod udp_runtime;
pub mod vless_enc;
pub mod vless_mux;
mod vless_mux_runtime;
pub mod vless_tls;
pub mod vless_ws;

pub use config::Config;

use crate::config::{Inbound, Outbound, SocksAuth};
use crate::dns::DnsClient;
use crate::router::{Destination, Router};
use crate::socks5::{SocksCredential, SocksRequest, UDP_ASSOCIATE};
use crate::vless_enc::{ClientInstance, ServerInstance, Session, VlessRequest, COMMAND_TCP};
use rand::RngCore;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

async fn serve_inbound(
    inbound: Inbound,
    config: Arc<Config>,
    dns: Arc<DnsClient>,
    router: Router,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match inbound {
        Inbound::Shadowsocks(inbound) => {
            protocol_runtime::serve_shadowsocks(inbound, config, dns, router, shutdown).await?
        }
        Inbound::Hysteria2(inbound) => {
            protocol_runtime::serve_hysteria2(inbound, config, dns, router, shutdown).await?
        }
        Inbound::Socks(inbound) => {
            let listener = TcpListener::bind((inbound.listen.as_str(), inbound.port)).await?;
            info!(tag = %inbound.tag, local = %listener.local_addr()?, "SOCKS5 inbound listening");
            let credential = match inbound.authentication {
                SocksAuth::None => SocksCredential::None,
                SocksAuth::Password { username, password } => {
                    SocksCredential::Password { username, password }
                }
            };
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    accepted = listener.accept() => {
                        let (stream, peer) = accepted?;
                        debug!(%peer, "accepted SOCKS connection");
                        let dns = Arc::clone(&dns);
                        let router = router.clone();
                        let config = Arc::clone(&config);
                        let credential = credential.clone();
                        let tag = inbound.tag.clone();
                        let udp = inbound.udp;
                        tokio::spawn(async move {
                            if let Err(error) = handle_socks(stream, peer, tag, credential, udp, dns, router, config).await {
                                warn!(%error, "SOCKS connection closed");
                            }
                        });
                    }
                }
            }
        }
        Inbound::VlessEnc(inbound) => {
            let spec = vless_enc::parse_encryption(&inbound.decryption, false)?;
            let server = Arc::new(ServerInstance::new(&spec)?);
            let uuid = vless_enc::parse_uuid(&inbound.uuid)?;
            let websocket_path = match inbound.network.as_str() {
                "tcp" => None,
                "ws" => Some(
                    inbound
                        .ws_path
                        .clone()
                        .ok_or("VLESS WebSocket path is required")?,
                ),
                _ => return Err("unsupported VLESS transport".into()),
            };
            let tls = match inbound.tls.as_ref() {
                Some(tls) => Some(load_vless_server_tls(tls)?),
                None => None,
            };
            let listener = TcpListener::bind((inbound.listen.as_str(), inbound.port)).await?;
            info!(tag = %inbound.tag, local = %listener.local_addr()?, "VLESS ENC inbound listening");
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    accepted = listener.accept() => {
                        let (stream, peer) = accepted?;
                        let server = Arc::clone(&server);
                        let dns = Arc::clone(&dns);
                        let router = router.clone();
                        let config = Arc::clone(&config);
                        let tag = inbound.tag.clone();
                        let websocket_path = websocket_path.clone();
                        let tls = tls.clone();
                        tokio::spawn(async move {
                            let result = tokio::time::timeout(
                                vless_tls::HANDSHAKE_TIMEOUT,
                                accept_vless_inbound(stream, websocket_path, tls),
                            )
                            .await;
                            let result = match result {
                                Ok(Ok(accepted)) => match accepted {
                                    AcceptedVless::Plain(stream) => {
                                        handle_vless(stream, peer, tag, uuid, server, dns, router, config).await
                                    }
                                    AcceptedVless::Tls(stream) => {
                                        handle_vless(stream, peer, tag, uuid, server, dns, router, config).await
                                    }
                                    AcceptedVless::Ws(stream) => {
                                        handle_vless(stream, peer, tag, uuid, server, dns, router, config).await
                                    }
                                    AcceptedVless::Wss(stream) => {
                                        handle_vless(stream, peer, tag, uuid, server, dns, router, config).await
                                    }
                                },
                                Ok(Err(error)) => Err(error),
                                Err(_) => Err("VLESS transport handshake timed out".into()),
                            };
                            if let Err(error) = result {
                                warn!(%error, "VLESS ENC connection closed");
                            }
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_socks(
    mut client: TcpStream,
    peer: SocketAddr,
    inbound: String,
    credential: SocksCredential,
    udp_enabled: bool,
    dns: Arc<DnsClient>,
    router: Router,
    config: Arc<Config>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let request = socks5::accept(&mut client, &credential).await?;
    if request.command == UDP_ASSOCIATE {
        if !udp_enabled {
            socks5::reply_failure(&mut client).await?;
            return Err("UDP associate is disabled".into());
        }
        return udp_associate(client, peer, inbound, request, dns, router, config).await;
    }
    let destination = Destination {
        host: request.host.clone(),
        port: request.port,
    };
    let outbound = router.select(&inbound, &destination).clone();
    match open_outbound_public(&outbound, &destination, &dns).await {
        Ok(remote) => {
            let bound = client.local_addr()?;
            socks5::reply_success(&mut client, bound).await?;
            relay(ClientSide::Plain::<tokio::net::TcpStream>(client), remote).await?;
        }
        Err(error) => {
            let _ = socks5::reply_failure(&mut client).await;
            return Err(error);
        }
    }
    Ok(())
}

enum AcceptedVless {
    Plain(TcpStream),
    Tls(vless_tls::TlsStream<TcpStream>),
    Ws(vless_ws::WsStream<TcpStream>),
    Wss(vless_ws::WsStream<vless_tls::TlsStream<TcpStream>>),
}

fn load_vless_server_tls(
    tls: &crate::config::VlessTlsInbound,
) -> Result<Arc<rustls::ServerConfig>, Box<dyn std::error::Error + Send + Sync>> {
    let certificate = std::fs::read(&tls.certificate)?;
    let private_key = std::fs::read(&tls.private_key)?;
    let certificates = vless_tls::load_certificate_chain(&certificate)?;
    let key = vless_tls::load_private_key(&private_key)?;
    let alpn = (!tls.alpn.is_empty()).then_some(tls.alpn.as_slice());
    Ok(vless_tls::server_config(certificates, key, alpn)?)
}

async fn accept_vless_inbound(
    stream: TcpStream,
    websocket_path: Option<String>,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> Result<AcceptedVless, Box<dyn std::error::Error + Send + Sync>> {
    match (websocket_path, tls) {
        (None, None) => Ok(AcceptedVless::Plain(stream)),
        (None, Some(config)) => Ok(AcceptedVless::Tls(
            vless_tls::TlsStream::server_handshake(stream, config).await?,
        )),
        (Some(path), None) => Ok(AcceptedVless::Ws(
            vless_ws::WsStream::server_accept(stream, &path).await?,
        )),
        (Some(path), Some(config)) => {
            let stream = vless_tls::TlsStream::server_handshake(stream, config).await?;
            Ok(AcceptedVless::Wss(
                vless_ws::WsStream::server_accept(stream, &path).await?,
            ))
        }
    }
}

pub(crate) enum VlessTransport {
    Tcp(TcpStream),
    Tls(vless_tls::TlsStream<TcpStream>),
    Ws(vless_ws::WsStream<TcpStream>),
    Wss(vless_ws::WsStream<vless_tls::TlsStream<TcpStream>>),
}

impl tokio::io::AsyncRead for VlessTransport {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            Self::Ws(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            Self::Wss(s) => std::pin::Pin::new(s).poll_read(cx, buf),
        }
    }
}
impl tokio::io::AsyncWrite for VlessTransport {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            Self::Ws(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            Self::Wss(s) => std::pin::Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => std::pin::Pin::new(s).poll_flush(cx),
            Self::Tls(s) => std::pin::Pin::new(s).poll_flush(cx),
            Self::Ws(s) => std::pin::Pin::new(s).poll_flush(cx),
            Self::Wss(s) => std::pin::Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            Self::Ws(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            Self::Wss(s) => std::pin::Pin::new(s).poll_shutdown(cx),
        }
    }
}
#[allow(clippy::too_many_arguments)]
async fn handle_vless<S>(
    mut client: S,
    _peer: SocketAddr,
    inbound: String,
    expected_uuid: [u8; 16],
    server: Arc<ServerInstance>,
    dns: Arc<DnsClient>,
    router: Router,
    _config: Arc<Config>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut session = server
        .handshake(&mut client)
        .await
        .map_err(|e| format!("server handshake: {e}"))?;
    let header = session
        .read_record(&mut client)
        .await
        .map_err(|e| format!("read VLESS header: {e}"))?;
    let (request, consumed) = VlessRequest::decode(&header)?;
    if request.uuid != expected_uuid {
        return Err("VLESS UUID rejected".into());
    }
    if request.command == vless_mux::COMMAND_MUX {
        return vless_mux_runtime::serve(
            client,
            session,
            header[consumed..].to_vec(),
            dns,
            router,
            inbound,
        )
        .await;
    }
    if request.command != COMMAND_TCP && request.command != vless_enc::COMMAND_UDP {
        return Err("unsupported VLESS command".into());
    }
    let destination = Destination {
        host: request.address.clone(),
        port: request.port,
    };
    let outbound = router.select(&inbound, &destination).clone();
    // A UDP request is routed per datagram by `relay_vless_xudp`; opening a
    // single outbound here would pin the whole stream to one target.
    let remote = if request.command == vless_enc::COMMAND_UDP {
        None
    } else {
        Some(open_outbound_public(&outbound, &destination, &dns).await?)
    };
    debug!(address=%request.address, port=request.port, command=request.command, "accepted VLESS request");
    session
        .write_record(&mut client, &vless_enc::encode_response())
        .await?;
    if request.command == vless_enc::COMMAND_UDP {
        return relay_vless_xudp(
            client,
            session,
            request,
            header[consumed..].to_vec(),
            dns,
            outbound,
        )
        .await;
    }
    let mut remote = remote.ok_or("TCP outbound is missing")?;
    if consumed < header.len() {
        remote.write(&header[consumed..]).await?;
    }
    relay(
        ClientSide::Encrypted {
            stream: client,
            session,
        },
        remote,
    )
    .await
}

async fn next_mux_frame(
    pending: &mut Vec<u8>,
) -> Result<Option<vless_mux::MuxFrame>, vless_enc::EncError> {
    if pending.is_empty() {
        return Ok(None);
    }
    let mut cursor = std::io::Cursor::new(pending.as_slice());
    match vless_mux::read_frame(&mut cursor).await {
        Ok(frame) => {
            let consumed = cursor.position() as usize;
            pending.drain(..consumed);
            Ok(Some(frame))
        }
        Err(vless_enc::EncError::Io(error))
            if error.kind() == std::io::ErrorKind::UnexpectedEof =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn relay_vless_xudp<S>(
    client: S,
    session: Session,
    request: VlessRequest,
    initial: Vec<u8>,
    dns: Arc<DnsClient>,
    outbound: Outbound,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let default_target = (request.address.clone(), request.port);
    let (mut input, mut output) = tokio::io::split(client);
    let (mut reader, mut writer) = session.into_split();
    let (record_tx, mut records) = tokio::sync::mpsc::channel::<Vec<u8>>(udp_runtime::QUEUE);
    // The reader task owns the inbound half, so it is aborted when this loop
    // ends instead of waiting forever on a socket nobody reads any more.
    let reader_task = tokio::spawn(async move {
        loop {
            match reader.read_record(&mut input).await {
                Ok(record) => {
                    if record_tx.send(record).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let (mut pairs, mut replies) = udp_runtime::Pairs::new();
    let dns = DnsClientHandle(dns);
    let mut pending = initial;
    let mut sweep = udp_runtime::sweep_interval();
    // Every early return must still stop the reader task, so the loop body runs
    // in an inner future and the abort happens exactly once, below.
    let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
        loop {
            while !pending.is_empty() {
                let consumed = route_xudp_record(
                    &pending,
                    &mut pairs,
                    &dns,
                    &outbound,
                    &default_target.0,
                    default_target.1,
                )
                .await?;
                if consumed == 0 {
                    break;
                }
                pending.drain(..consumed);
            }
            tokio::select! {
                record = records.recv() => match record {
                    Some(record) => {
                        pending.extend(record);
                        // A whole packet is always consumed above, so only one
                        // partial frame can ever be held here.
                        if pending.len() > udp_runtime::MAX_REASSEMBLY {
                            return Err("VLESS XUDP stream exceeded its reassembly limit".into());
                        }
                    }
                    None => break,
                },
                reply = udp_runtime::next_event(&mut replies, &mut sweep) => {
                    if let Some(reply) = reply {
                        let host = if reply.host.is_empty() { &default_target.0 } else { &reply.host };
                        let port = if reply.port == 0 { default_target.1 } else { reply.port };
                        let packet = vless_enc::encode_xudp_packet_to(host, port, &reply.payload)?;
                        writer.write_record(&mut output, &packet).await?;
                    } else {
                        pairs.sweep();
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    // Dropping the pair queues closes every upstream, and the reader is stopped
    // whether the loop ended normally or failed.
    drop(pairs);
    reader_task.abort();
    result
}

/// Routes every whole XUDP packet at the front of `pending`. Returns how many
/// bytes were consumed; `0` means a packet is still arriving.
#[allow(clippy::too_many_arguments)]
async fn route_xudp_record(
    pending: &[u8],
    pairs: &mut udp_runtime::Pairs,
    dns: &DnsClientHandle,
    outbound: &Outbound,
    default_host: &str,
    default_port: u16,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    let Some((packets, consumed)) = vless_enc::try_decode_xudp_packets(pending)? else {
        return Ok(0);
    };
    for packet in &packets {
        if packet.payload.is_empty() {
            continue;
        }
        let host = if packet.address.is_empty() {
            default_host.to_owned()
        } else {
            packet.address.clone()
        };
        let port = if packet.port == 0 {
            default_port
        } else {
            packet.port
        };
        if !pairs.send(xudp_client(), &host, port, &packet.payload) {
            let outbound = outbound.clone();
            let dns = dns.clone();
            pairs.open(
                xudp_client(),
                host.clone(),
                port,
                packet.payload.clone(),
                move |host, port| dial_xudp_uplink(outbound, dns, host, port),
            );
        }
    }
    Ok(consumed)
}

/// Stand-in client address for one VLESS XUDP stream.
fn xudp_client() -> SocketAddr {
    SocketAddr::new(std::net::Ipv4Addr::UNSPECIFIED.into(), 0)
}

/// A cheap clone of the shared resolver handle.
#[derive(Clone)]
struct DnsClientHandle(Arc<DnsClient>);

/// Dials any supported UDP upstream for one XUDP pair.
async fn dial_xudp_uplink(
    outbound: Outbound,
    dns: DnsClientHandle,
    host: String,
    port: u16,
) -> Result<udp_runtime::Uplink, String> {
    let destination = Destination { host, port };
    match &outbound {
        Outbound::Direct(_) => {
            let address = dns
                .0
                .resolve(&destination.host)
                .await
                .map_err(|error| format!("UDP DNS failed: {error}"))?
                .into_iter()
                .next()
                .ok_or("DNS returned no UDP address")?;
            let remote = UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|error| error.to_string())?;
            remote
                .connect(SocketAddr::from((address, destination.port)))
                .await
                .map_err(|error| error.to_string())?;
            Ok(udp_runtime::Uplink::Direct(Arc::new(remote)))
        }
        Outbound::Socks(remote) => {
            if !remote.udp {
                return Err("SOCKS outbound UDP is disabled".into());
            }
            let link = connect_socks_udp(remote, &dns.0)
                .await
                .map_err(|error| error.to_string())?;
            let RemoteLink::Socks {
                stream,
                _relay,
                peer,
            } = link
            else {
                return Err("SOCKS UDP outbound was not established".into());
            };
            Ok(udp_runtime::Uplink::Socks {
                relay: peer,
                local: Arc::new(stream),
                _control: _relay,
            })
        }
        Outbound::Shadowsocks(remote) => {
            let link = protocol_runtime::connect_shadowsocks_udp(remote, &destination, &dns.0)
                .await
                .map_err(|error| error.to_string())?;
            let RemoteLink::ShadowsocksUdp {
                socket,
                cipher,
                salt_len,
                ..
            } = link
            else {
                return Err("Shadowsocks UDP outbound was not established".into());
            };
            let server = socket.peer_addr().map_err(|error| error.to_string())?;
            Ok(udp_runtime::Uplink::Shadowsocks {
                server,
                local: Arc::new(socket),
                cipher,
                salt_len,
            })
        }
        Outbound::Hysteria2(remote) => {
            let link = protocol_runtime::connect_hysteria2_udp(remote, &destination, &dns.0)
                .await
                .map_err(|error| error.to_string())?;
            let RemoteLink::Hysteria2Udp { association, .. } = link else {
                return Err("Hysteria2 UDP outbound was not established".into());
            };
            Ok(udp_runtime::Uplink::Hysteria2(association))
        }
        Outbound::VlessEnc(remote) => {
            // A mux outbound shares one carrier between every child, so the
            // carrier frames each datagram with its own destination.
            if remote.mux {
                let link = vless_mux_runtime::connect(remote, &destination, &dns.0, true)
                    .await
                    .map_err(|error| error.to_string())?;
                let RemoteLink::Mux(stream) = link else {
                    return Err("VLESS Mux outbound was not established".into());
                };
                return Ok(udp_runtime::Uplink::Mux(stream));
            }
            let (stream, session) = connect_vless_udp_session(remote, &destination, &dns.0)
                .await
                .map_err(|error| error.to_string())?;
            let (reader, writer) = session.into_split();
            Ok(udp_runtime::Uplink::Vless(Box::new(
                udp_runtime::VlessUplink {
                    stream,
                    reader,
                    writer,
                    pending: Vec::new(),
                    decoded: std::collections::VecDeque::new(),
                },
            )))
        }
    }
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum RemoteLink {
    Plain(TcpStream),
    Udp(UdpSocket),
    Socks {
        stream: UdpSocket,
        _relay: TcpStream,
        peer: SocketAddr,
    },
    Shadowsocks {
        stream: TcpStream,
        codec: shadowsocks::TcpClientCodec,
    },
    ShadowsocksUdp {
        socket: UdpSocket,
        cipher: shadowsocks::UdpCipher,
        host: String,
        port: u16,
        salt_len: usize,
    },
    Hysteria2(hysteria2::TcpStream),
    Hysteria2Udp {
        association: hysteria2::UdpAssociation,
        host: String,
        port: u16,
    },
    Mux(vless_mux_runtime::MuxStream),
    Encrypted {
        stream: VlessTransport,
        session: Session,
    },
}

impl RemoteLink {
    pub(crate) fn shadowsocks(stream: TcpStream, codec: shadowsocks::TcpClientCodec) -> Self {
        Self::Shadowsocks { stream, codec }
    }

    pub(crate) fn shadowsocks_udp(
        socket: UdpSocket,
        cipher: shadowsocks::UdpCipher,
        host: String,
        port: u16,
        salt_len: usize,
    ) -> Self {
        Self::ShadowsocksUdp {
            socket,
            cipher,
            host,
            port,
            salt_len,
        }
    }

    pub(crate) fn hysteria2(stream: hysteria2::TcpStream) -> Self {
        Self::Hysteria2(stream)
    }

    pub(crate) fn hysteria2_udp(
        association: hysteria2::UdpAssociation,
        host: String,
        port: u16,
    ) -> Self {
        Self::Hysteria2Udp {
            association,
            host,
            port,
        }
    }
    async fn write(
        &mut self,
        bytes: &[u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        match self {
            Self::Mux(stream) => stream.write(bytes).await?,
            Self::Plain(stream) => stream.write_all(bytes).await?,
            Self::Udp(_) | Self::Socks { .. } => {
                return Err("TCP bytes cannot be written to a UDP outbound".into())
            }
            Self::Encrypted { stream, session } => match stream {
                VlessTransport::Tcp(stream) => session.write_record(stream, bytes).await?,
                VlessTransport::Tls(stream) => session.write_record(stream, bytes).await?,
                VlessTransport::Ws(stream) => session.write_record(stream, bytes).await?,
                VlessTransport::Wss(stream) => session.write_record(stream, bytes).await?,
            },
            Self::Shadowsocks { stream, codec } => {
                stream.write_all(&codec.encode(bytes)?).await?;
            }
            Self::Hysteria2(stream) => stream.write_all(bytes).await?,
            Self::ShadowsocksUdp {
                socket,
                cipher,
                host,
                port,
                salt_len,
            } => {
                let mut salt = vec![0u8; *salt_len];
                let mut nonce = [0u8; 24];
                rand::thread_rng().fill_bytes(&mut salt);
                rand::thread_rng().fill_bytes(&mut nonce);
                let packet = cipher.encrypt_request(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|time| time.as_secs())
                        .unwrap_or(0),
                    host,
                    *port,
                    &[],
                    bytes,
                    &salt,
                    &nonce,
                )?;
                socket.send(&packet).await?;
            }
            Self::Hysteria2Udp {
                association,
                host,
                port,
            } => association.send_to(host, *port, bytes).await?,
        }
        Ok(())
    }

    /// Sends one UDP datagram to `host:port` through this link.
    pub(crate) async fn send_to(
        &mut self,
        host: &str,
        port: u16,
        bytes: &[u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        match self {
            Self::Mux(stream) => stream.send_to(host, port, bytes).await?,
            Self::Udp(socket) => {
                socket.send(bytes).await?;
            }
            Self::Socks { stream, peer, .. } => {
                stream
                    .send_to(&socks5::encode_udp_packet(host, port, bytes), *peer)
                    .await?;
            }
            Self::Encrypted { stream, session } => {
                let record = vless_enc::encode_xudp_packet_to(host, port, bytes)?;
                match stream {
                    VlessTransport::Tcp(stream) => session.write_record(stream, &record).await?,
                    VlessTransport::Tls(stream) => session.write_record(stream, &record).await?,
                    VlessTransport::Ws(stream) => session.write_record(stream, &record).await?,
                    VlessTransport::Wss(stream) => session.write_record(stream, &record).await?,
                }
            }
            Self::ShadowsocksUdp {
                socket,
                cipher,
                salt_len,
                ..
            } => {
                let mut salt = vec![0u8; *salt_len];
                let mut nonce = [0u8; 24];
                rand::thread_rng().fill_bytes(&mut salt);
                rand::thread_rng().fill_bytes(&mut nonce);
                let packet = cipher.encrypt_request(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|time| time.as_secs())
                        .unwrap_or(0),
                    host,
                    port,
                    &[],
                    bytes,
                    &salt,
                    &nonce,
                )?;
                socket.send(&packet).await?;
            }
            Self::Hysteria2Udp { association, .. } => {
                association.send_to(host, port, bytes).await?
            }
            Self::Plain(_) | Self::Shadowsocks { .. } | Self::Hysteria2(_) => {
                return Err("UDP datagrams cannot be written to a TCP outbound".into())
            }
        }
        Ok(())
    }

    /// Receives one UDP datagram and the source it came from.
    pub(crate) async fn read_packet(
        &mut self,
    ) -> Result<Option<(Vec<u8>, String, u16)>, Box<dyn std::error::Error + Send + Sync>> {
        let mut buffer = vec![0u8; 65_535];
        match self {
            Self::Mux(stream) => Ok(stream.recv_from().await?),
            Self::Udp(socket) => {
                let size = socket.recv(&mut buffer).await?;
                Ok(Some((buffer[..size].to_vec(), String::new(), 0)))
            }
            Self::Socks { stream, peer, .. } => {
                let (size, from) = stream.recv_from(&mut buffer).await?;
                if from != *peer {
                    return Ok(None);
                }
                let (host, port, payload) = socks5::decode_udp_packet(&buffer[..size])?;
                Ok(Some((payload, host, port)))
            }
            Self::Encrypted { stream, session } => {
                let record = match stream {
                    VlessTransport::Tcp(stream) => session.read_record(stream).await?,
                    VlessTransport::Tls(stream) => session.read_record(stream).await?,
                    VlessTransport::Ws(stream) => session.read_record(stream).await?,
                    VlessTransport::Wss(stream) => session.read_record(stream).await?,
                };
                let Some((packets, consumed)) = vless_enc::try_decode_xudp_packets(&record)? else {
                    return Ok(None);
                };
                if consumed != record.len() {
                    return Err("VLESS XUDP record carries an incomplete frame".into());
                }
                let packet = packets.into_iter().next().ok_or("empty XUDP record")?;
                Ok(Some((packet.payload, packet.address, packet.port)))
            }
            Self::ShadowsocksUdp { socket, cipher, .. } => {
                let size = socket.recv(&mut buffer).await?;
                let message = cipher.decrypt(
                    &buffer[..size],
                    false,
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|time| time.as_secs())
                        .unwrap_or(0),
                )?;
                Ok(Some((
                    message.payload,
                    message.target.host,
                    message.target.port,
                )))
            }
            Self::Hysteria2Udp { association, .. } => {
                let datagram = association.recv().await?;
                let (host, port) = hysteria2::split_host_port(&datagram.address)?;
                Ok(Some((datagram.data, host, port)))
            }
            Self::Plain(_) | Self::Shadowsocks { .. } | Self::Hysteria2(_) => {
                Err("UDP datagrams cannot be read from a TCP outbound".into())
            }
        }
    }

    async fn read(&mut self) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
        let mut buffer = vec![0u8; 16 * 1024];
        let read = match self {
            Self::Mux(stream) => return stream.read().await,
            Self::Plain(stream) => stream.read(&mut buffer).await?,
            Self::Udp(_) | Self::Socks { .. } => {
                return Err("TCP bytes cannot be read from a UDP outbound".into())
            }
            Self::Encrypted { stream, session } => {
                let record = match stream {
                    VlessTransport::Tcp(stream) => session.read_record(stream).await?,
                    VlessTransport::Tls(stream) => session.read_record(stream).await?,
                    VlessTransport::Ws(stream) => session.read_record(stream).await?,
                    VlessTransport::Wss(stream) => session.read_record(stream).await?,
                };
                return Ok((!record.is_empty()).then_some(record));
            }
            Self::Shadowsocks { stream, codec } => loop {
                let read = stream.read(&mut buffer).await?;
                if read == 0 {
                    return Ok(None);
                }
                let plain = codec.decode(&buffer[..read])?;
                if !plain.is_empty() {
                    return Ok(Some(plain));
                }
            },
            Self::Hysteria2(stream) => stream.read(&mut buffer).await?,
            Self::ShadowsocksUdp { socket, cipher, .. } => {
                let size = socket.recv(&mut buffer).await?;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|time| time.as_secs())
                    .unwrap_or(0);
                let message = cipher.decrypt(&buffer[..size], false, now)?;
                return Ok(Some(message.payload));
            }
            Self::Hysteria2Udp { association, .. } => {
                return Ok(Some(association.recv().await?.data))
            }
        };
        Ok((read > 0).then(|| {
            buffer.truncate(read);
            buffer
        }))
    }
}

pub(crate) async fn open_udp_outbound_public(
    outbound: &Outbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<RemoteLink, Box<dyn std::error::Error + Send + Sync>> {
    let _ = destination;
    match outbound {
        Outbound::Direct(_) => {
            let address = dns
                .resolve(&destination.host)
                .await?
                .into_iter()
                .next()
                .ok_or("DNS returned no UDP address")?;
            let socket = UdpSocket::bind("0.0.0.0:0").await?;
            socket
                .connect(SocketAddr::from((address, destination.port)))
                .await?;
            Ok(RemoteLink::Udp(socket))
        }
        Outbound::Socks(remote) => {
            if !remote.udp {
                return Err("SOCKS outbound UDP is disabled".into());
            }
            connect_socks_udp(remote, dns).await
        }
        Outbound::VlessEnc(remote) => {
            if remote.mux {
                return vless_mux_runtime::connect(remote, destination, dns, true).await;
            }
            // One whole session stays here because a mux child owns this link
            // alone and reads and writes it in sequence. A pair-based UDP relay
            // splits the session in `dial_xudp_uplink` instead.
            connect_vless_udp_session(remote, destination, dns)
                .await
                .map(|(stream, session)| RemoteLink::Encrypted { stream, session })
        }
        Outbound::Shadowsocks(remote) => {
            protocol_runtime::connect_shadowsocks_udp(remote, destination, dns).await
        }
        Outbound::Hysteria2(remote) => {
            protocol_runtime::connect_hysteria2_udp(remote, destination, dns).await
        }
    }
}

pub(crate) async fn open_outbound_public(
    outbound: &Outbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<RemoteLink, Box<dyn std::error::Error + Send + Sync>> {
    match outbound {
        Outbound::Direct(_) => Ok(RemoteLink::Plain(connect_direct(destination, dns).await?)),
        Outbound::Socks(remote) => connect_socks(remote, destination, dns).await,
        Outbound::VlessEnc(remote) => {
            if remote.mux {
                return vless_mux_runtime::connect(remote, destination, dns, false).await;
            }
            let (stream, session) = connect_vless(remote, destination, dns).await?;
            Ok(RemoteLink::Encrypted { stream, session })
        }
        Outbound::Shadowsocks(remote) => {
            protocol_runtime::connect_shadowsocks(remote, destination, dns).await
        }
        Outbound::Hysteria2(remote) => {
            protocol_runtime::connect_hysteria2(remote, destination, dns).await
        }
    }
}

async fn connect_direct(
    destination: &Destination,
    dns: &DnsClient,
) -> Result<TcpStream, Box<dyn std::error::Error + Send + Sync>> {
    let addresses = dns.resolve(&destination.host).await?;
    let mut last = None;
    for address in addresses {
        match TcpStream::connect((address, destination.port)).await {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(last
        .map(|error| error.into())
        .unwrap_or_else(|| "DNS returned no address".into()))
}

async fn connect_socks(
    outbound: &crate::config::SocksOutbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<RemoteLink, Box<dyn std::error::Error + Send + Sync>> {
    let addresses = dns.resolve(&outbound.address).await?;
    let mut last = None;
    for address in addresses {
        match TcpStream::connect((address, outbound.port)).await {
            Ok(mut stream) => {
                socks5::client_connect(
                    &mut stream,
                    destination,
                    &outbound.username,
                    &outbound.password,
                )
                .await?;
                return Ok(RemoteLink::Plain(stream));
            }
            Err(error) => last = Some(error),
        }
    }
    Err(last
        .map(|error| error.into())
        .unwrap_or_else(|| "DNS returned no SOCKS address".into()))
}

async fn connect_socks_udp(
    outbound: &crate::config::SocksOutbound,
    dns: &DnsClient,
) -> Result<RemoteLink, Box<dyn std::error::Error + Send + Sync>> {
    let addresses = dns.resolve(&outbound.address).await?;
    let mut control = None;
    for address in addresses {
        if let Ok(stream) = TcpStream::connect((address, outbound.port)).await {
            control = Some(stream);
            break;
        }
    }
    let mut control = control.ok_or("SOCKS UDP upstream is unreachable")?;
    let mut peer =
        socks5::client_udp_associate(&mut control, &outbound.username, &outbound.password).await?;
    if peer.ip().is_unspecified() {
        peer.set_ip(control.peer_addr()?.ip());
    }
    Ok(RemoteLink::Socks {
        stream: UdpSocket::bind("0.0.0.0:0").await?,
        _relay: control,
        peer,
    })
}

fn vless_client_tls(
    tls: &crate::config::VlessTlsOutbound,
    websocket: bool,
) -> Result<std::sync::Arc<rustls::ClientConfig>, Box<dyn std::error::Error + Send + Sync>> {
    let alpn = (!tls.alpn.is_empty()).then_some(tls.alpn.as_slice());
    Ok(vless_tls::client_config(alpn, websocket)?)
}

async fn connect_vless_transport(
    outbound: &crate::config::VlessEncOutbound,
    dns: &DnsClient,
) -> Result<VlessTransport, Box<dyn std::error::Error + Send + Sync>> {
    let addresses = dns.resolve(&outbound.address).await?;
    let mut last: Option<Box<dyn std::error::Error + Send + Sync>> = None;
    for address in addresses {
        let stream = match TcpStream::connect((address, outbound.port)).await {
            Ok(stream) => stream,
            Err(error) => {
                last = Some(error.into());
                continue;
            }
        };
        // Without TLS there is no SNI, so a WebSocket or HTTP host must be the
        // configured address; with TLS the server name is what a real client
        // sends, which is also what the server routes on.
        let host = outbound
            .tls
            .as_ref()
            .map(|tls| tls.server_name.as_str())
            .unwrap_or(outbound.address.as_str());
        let transport = match (outbound.network.as_str(), outbound.tls.as_ref()) {
            ("tcp", None) => Ok(VlessTransport::Tcp(stream)),
            ("tcp", Some(tls)) => {
                let config = vless_client_tls(tls, false)?;
                let name = vless_tls::server_name(&tls.server_name)?;
                vless_tls::TlsStream::client_handshake(stream, config, name)
                    .await
                    .map(VlessTransport::Tls)
            }
            ("ws", None) => {
                let path = outbound
                    .ws_path
                    .as_deref()
                    .ok_or("VLESS WebSocket path is required")?;
                vless_ws::WsStream::client_connect(stream, path, host)
                    .await
                    .map(VlessTransport::Ws)
            }
            ("ws", Some(tls)) => {
                let path = outbound
                    .ws_path
                    .as_deref()
                    .ok_or("VLESS WebSocket path is required")?;
                let config = vless_client_tls(tls, true)?;
                let name = vless_tls::server_name(&tls.server_name)?;
                let stream = vless_tls::TlsStream::client_handshake(stream, config, name).await?;
                vless_ws::WsStream::client_connect(stream, path, host)
                    .await
                    .map(VlessTransport::Wss)
            }
            _ => return Err("unsupported VLESS transport".into()),
        };
        match transport {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error.into()),
        }
    }
    Err(last.unwrap_or_else(|| "VLESS outbound connection failed".into()))
}

pub(crate) async fn connect_vless_session(
    outbound: &crate::config::VlessEncOutbound,
    dns: &DnsClient,
) -> Result<(VlessTransport, Session), Box<dyn std::error::Error + Send + Sync>> {
    let spec = vless_enc::parse_encryption(&outbound.encryption, true)?;
    let instance = ClientInstance::new(&spec)?;
    match connect_vless_transport(outbound, dns).await? {
        VlessTransport::Tcp(mut stream) => {
            let session = instance.handshake(&mut stream).await?;
            Ok((VlessTransport::Tcp(stream), session))
        }
        VlessTransport::Tls(mut stream) => {
            let session = instance.handshake(&mut stream).await?;
            Ok((VlessTransport::Tls(stream), session))
        }
        VlessTransport::Ws(mut stream) => {
            let session = instance.handshake(&mut stream).await?;
            Ok((VlessTransport::Ws(stream), session))
        }
        VlessTransport::Wss(mut stream) => {
            let session = instance.handshake(&mut stream).await?;
            Ok((VlessTransport::Wss(stream), session))
        }
    }
}

async fn connect_vless(
    outbound: &crate::config::VlessEncOutbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<(VlessTransport, Session), Box<dyn std::error::Error + Send + Sync>> {
    let uuid = vless_enc::parse_uuid(&outbound.uuid)?;
    let (mut stream, mut session) = connect_vless_session(outbound, dns).await?;
    let request = VlessRequest::tcp(uuid, &destination.host, destination.port).encode();
    match &mut stream {
        VlessTransport::Tcp(stream) => {
            session.write_record(stream, &request).await?;
            vless_enc::decode_response(&session.read_record(stream).await?)?;
        }
        VlessTransport::Tls(stream) => {
            session.write_record(stream, &request).await?;
            vless_enc::decode_response(&session.read_record(stream).await?)?;
        }
        VlessTransport::Ws(stream) => {
            session.write_record(stream, &request).await?;
            vless_enc::decode_response(&session.read_record(stream).await?)?;
        }
        VlessTransport::Wss(stream) => {
            session.write_record(stream, &request).await?;
            vless_enc::decode_response(&session.read_record(stream).await?)?;
        }
    }
    Ok((stream, session))
}

async fn relay<S>(
    mut local: ClientSide<S>,
    mut remote: RemoteLink,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        tokio::select! {
            biased;
            read = local.read(&mut buffer) => {
                let read = read?;
                if read == 0 { break; }
                remote.write(&buffer[..read]).await?;
            }
            incoming = remote.read() => match incoming? {
                Some(bytes) => local.write(&bytes).await?,
                None => break,
            }
        }
    }
    Ok(())
}

#[allow(clippy::large_enum_variant)]
enum ClientSide<S> {
    Plain(TcpStream),
    Encrypted { stream: S, session: Session },
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin> ClientSide<S> {
    async fn read(
        &mut self,
        buffer: &mut [u8],
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        match self {
            Self::Plain(stream) => Ok(stream.read(buffer).await?),
            Self::Encrypted { stream, session } => Ok(session.read_some(stream, buffer).await?),
        }
    }

    async fn write(
        &mut self,
        bytes: &[u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        match self {
            Self::Plain(stream) => stream.write_all(bytes).await?,
            Self::Encrypted { stream, session } => session.write_record(stream, bytes).await?,
        }
        Ok(())
    }
}

async fn udp_associate(
    mut control: TcpStream,
    peer: SocketAddr,
    inbound: String,
    request: SocksRequest,
    dns: Arc<DnsClient>,
    router: Router,
    _config: Arc<Config>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let socket = Arc::new(udp_runtime::association_socket(&control).await?);
    socks5::reply_success(&mut control, socket.local_addr()?).await?;
    // The IP is always constrained to the TCP control peer. A client often
    // sends port 0 for an unspecified UDP source port, which means the server
    // must bind the association to the first source port observed on that IP.
    let expected_ip = if request.host == "0.0.0.0" || request.host == "::" {
        peer.ip()
    } else {
        request.host.parse::<std::net::IpAddr>()?
    };
    let expected_port = request.port;
    let (mut pairs, mut replies) = udp_runtime::Pairs::new();
    let mut buffer = vec![0u8; 65_535];
    let mut sweep = udp_runtime::sweep_interval();
    loop {
        tokio::select! {
            result = control.read_u8() => { if result.is_err() { break; } }
            received = socket.recv_from(&mut buffer) => {
                let (size, from) = received?;
                // Only the declared client IP may inject datagrams. If the
                // request included a source port, enforce it as well; port 0
                // explicitly means the client did not know it at setup time.
                if from.ip() != expected_ip || (expected_port != 0 && from.port() != expected_port) {
                    debug!(%from, "dropped SOCKS UDP datagram from an unexpected source");
                    continue;
                }
                let client = SocketAddr::new(from.ip(), from.port());
                let (host, port, payload) = match socks5::decode_udp_packet(&buffer[..size]) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        debug!(%error, "dropped malformed SOCKS UDP datagram");
                        continue;
                    }
                };
                let destination = Destination { host: host.clone(), port };
                if !pairs.send(client, &host, port, &payload) {
                    let outbound = router.select(&inbound, &destination).clone();
                    let dns = Arc::clone(&dns);
                    pairs.open(client, host.clone(), port, payload, move |host, port| {
                        dial_udp_outbound(outbound, dns, host, port)
                    });
                }
            }
            reply = udp_runtime::next_event(&mut replies, &mut sweep) => {
                if let Some(reply) = reply {
                    // The reply leaves from the association socket, which is
                    // the address the client was told to expect.
                    let packet = udp_runtime::socks_reply(&reply);
                    let _ = socket.send_to(&packet, reply.client).await;
                } else {
                    pairs.sweep();
                }
            }
        }
    }
    Ok(())
}

/// Dials one UDP upstream for `(host, port)` on behalf of a SOCKS association.
/// Runs inside the pair's own task, so the association loop never waits on it.
async fn dial_udp_outbound(
    outbound: Outbound,
    dns: Arc<DnsClient>,
    host: String,
    port: u16,
) -> Result<udp_runtime::Uplink, String> {
    let destination = Destination { host, port };
    match &outbound {
        Outbound::Direct(_) => {
            let address = dns
                .resolve(&destination.host)
                .await
                .map_err(|error| format!("UDP DNS failed: {error}"))?
                .into_iter()
                .next()
                .ok_or("DNS returned no UDP address")?;
            let remote = UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|error| error.to_string())?;
            remote
                .connect(SocketAddr::from((address, destination.port)))
                .await
                .map_err(|error| error.to_string())?;
            Ok(udp_runtime::Uplink::Direct(Arc::new(remote)))
        }
        Outbound::Socks(remote) => {
            if !remote.udp {
                return Err("SOCKS outbound UDP is disabled".into());
            }
            let link = connect_socks_udp(remote, &dns)
                .await
                .map_err(|error| error.to_string())?;
            let RemoteLink::Socks {
                stream,
                _relay,
                peer,
            } = link
            else {
                return Err("SOCKS UDP outbound was not established".into());
            };
            Ok(udp_runtime::Uplink::Socks {
                relay: peer,
                local: Arc::new(stream),
                _control: _relay,
            })
        }
        Outbound::Shadowsocks(remote) => {
            let link = protocol_runtime::connect_shadowsocks_udp(remote, &destination, &dns)
                .await
                .map_err(|error| error.to_string())?;
            let RemoteLink::ShadowsocksUdp {
                socket,
                cipher,
                salt_len,
                ..
            } = link
            else {
                return Err("Shadowsocks UDP outbound was not established".into());
            };
            let server = socket.peer_addr().map_err(|error| error.to_string())?;
            Ok(udp_runtime::Uplink::Shadowsocks {
                server,
                local: Arc::new(socket),
                cipher,
                salt_len,
            })
        }
        Outbound::Hysteria2(remote) => {
            let link = protocol_runtime::connect_hysteria2_udp(remote, &destination, &dns)
                .await
                .map_err(|error| error.to_string())?;
            let RemoteLink::Hysteria2Udp { association, .. } = link else {
                return Err("Hysteria2 UDP outbound was not established".into());
            };
            Ok(udp_runtime::Uplink::Hysteria2(association))
        }
        Outbound::VlessEnc(remote) => {
            if remote.mux {
                let link = vless_mux_runtime::connect(remote, &destination, &dns, true)
                    .await
                    .map_err(|error| error.to_string())?;
                let RemoteLink::Mux(stream) = link else {
                    return Err("VLESS Mux outbound was not established".into());
                };
                return Ok(udp_runtime::Uplink::Mux(stream));
            }
            // XUDP over a command-2 stream. Each pair owns one session because
            // the target is fixed in the VLESS request header, and the AEAD is
            // split so writing a datagram never holds the read direction.
            let (stream, session) = connect_vless_udp_session(remote, &destination, &dns)
                .await
                .map_err(|error| error.to_string())?;
            let (reader, writer) = session.into_split();
            Ok(udp_runtime::Uplink::Vless(Box::new(
                udp_runtime::VlessUplink {
                    stream,
                    reader,
                    writer,
                    pending: Vec::new(),
                    decoded: std::collections::VecDeque::new(),
                },
            )))
        }
    }
}

/// Opens one VLESS command-2 session and waits for its acceptance record.
///
/// Returns the transport plus a whole [`Session`]: only the handshake needs
/// both AEAD directions, and the caller keeps one owner for it. A caller that
/// must read and write concurrently splits it with [`Session::into_split`].
pub(crate) async fn connect_vless_udp_session(
    outbound: &crate::config::VlessEncOutbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<(VlessTransport, Session), Box<dyn std::error::Error + Send + Sync>> {
    if outbound.mux {
        return Err("VLESS UDP over Mux is not supported".into());
    }
    let uuid = vless_enc::parse_uuid(&outbound.uuid)?;
    let (mut stream, mut session) = connect_vless_session(outbound, dns).await?;
    let request = VlessRequest::udp(uuid, &destination.host, destination.port).encode();
    session.write_record(&mut stream, &request).await?;
    let response = session.read_record(&mut stream).await?;
    vless_enc::decode_response(&response)?;
    Ok((stream, session))
}

pub async fn serve(config: Config) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let dns = Arc::new(DnsClient::new(&config.dns).await?);
    let rule_sets = crate::rule_sources::fetch::load_configured(&config.routing.rule_sets)?;
    let router = Router::with_rule_sets(Arc::new(config.clone()), rule_sets);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = Vec::new();
    if config
        .routing
        .rule_sets
        .iter()
        .any(|source| source.interval_seconds > 0)
    {
        let refresh_interval = config
            .routing
            .rule_sets
            .iter()
            .filter(|source| source.interval_seconds > 0)
            .map(|source| source.interval_seconds)
            .min()
            .unwrap_or(60);
        let sources = config.routing.rule_sets.clone();
        let refresh_router = router.clone();
        let mut refresh_shutdown = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = refresh_shutdown.changed() => break,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(refresh_interval)) => {
                        let sources = sources.clone();
                        match tokio::task::spawn_blocking(move || {
                            crate::rule_sources::fetch::load_configured(&sources)
                        })
                        .await
                        {
                            Ok(Ok(sets)) => refresh_router.replace_rule_sets(sets),
                            Ok(Err(error)) => tracing::warn!(%error, "rule set refresh failed"),
                            Err(error) => tracing::warn!(%error, "rule set refresh task failed"),
                        }
                    }
                }
            }
        }));
    }
    if let Some(server) = &config.dns.server {
        let mut routes = Vec::with_capacity(server.routes.len());
        for route in &server.routes {
            let mut resolver_options = hickory_resolver::config::ResolverOpts::default();
            resolver_options.timeout = std::time::Duration::from_millis(route.timeout_ms);
            resolver_options.attempts = usize::from(route.retries);
            let bootstrap = route
                .bootstrap
                .iter()
                .map(|ip| ip.parse::<std::net::IpAddr>())
                .collect::<Result<Vec<_>, _>>()?;
            let parsed = url::Url::parse(&route.doh)?;
            let host = parsed
                .host_str()
                .ok_or("DNS route DoH URL is missing a host")?;
            let servers = hickory_resolver::config::NameServerConfigGroup::from_ips_https(
                &bootstrap,
                parsed.port().unwrap_or(443),
                host.to_owned(),
                true,
            )
            .into_inner()
            .into_iter()
            .map(|mut server| {
                server.http_endpoint = Some(format!(
                    "{}{}",
                    parsed.path(),
                    parsed
                        .query()
                        .map(|query| format!("?{query}"))
                        .unwrap_or_default()
                ));
                server
            })
            .collect::<Vec<_>>();
            if servers.is_empty() {
                return Err(format!(
                    "DNS route {} has no valid bootstrap IP addresses",
                    route.doh
                )
                .into());
            }
            let resolver_config =
                hickory_resolver::config::ResolverConfig::from_parts(None, Vec::new(), servers);
            let resolver = hickory_resolver::Resolver::builder_with_config(
                resolver_config,
                hickory_resolver::name_server::TokioConnectionProvider::default(),
            )
            .with_options(resolver_options)
            .build();
            routes.push(dns_server::DnsRoute {
                qtypes: route.qtypes.clone(),
                upstream: Arc::new(resolver),
            });
        }
        let routes = Arc::new(routes);
        let listen: SocketAddr = server.listen.parse()?;
        let mut udp_shutdown = shutdown_rx.clone();
        let udp_routes = Arc::clone(&routes);
        tasks.push(tokio::spawn(async move {
            tokio::select! {
                result = dns_server::serve_udp(listen, udp_routes) => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "DNS UDP listener stopped");
                    }
                }
                _ = udp_shutdown.changed() => {}
            }
        }));
        let mut tcp_shutdown = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            tokio::select! {
                result = dns_server::serve_tcp(listen, routes) => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "DNS TCP listener stopped");
                    }
                }
                _ = tcp_shutdown.changed() => {}
            }
        }));
    }
    for inbound in config.inbounds.clone() {
        let dns = Arc::clone(&dns);
        let router = router.clone();
        let config = Arc::new(config.clone());
        let mut shutdown = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(error) = serve_inbound(inbound, config, dns, router, &mut shutdown).await {
                error!(%error, "inbound stopped");
            }
        }));
    }
    tokio::select! { _ = tokio::signal::ctrl_c() => info!("received SIGINT, shutting down"), _ = terminate() => info!("received SIGTERM, shutting down"), }
    let _ = shutdown_tx.send(true);
    for task in tasks {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
    }
    Ok(())
}
async fn terminate() {
    #[cfg(unix)]
    {
        let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM");
        signal.recv().await;
    }
    #[cfg(not(unix))]
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod mux_stream_tests {
    use super::*;

    /// A frame split across two records is reassembled, and a frame that is
    /// still incomplete leaves the buffer untouched instead of being dropped.
    #[tokio::test]
    async fn partial_mux_frame_waits_for_the_rest_of_the_record() {
        let frame = vless_mux::MuxFrame::open(7, "example.com", 443, b"hello").unwrap();
        let bytes = frame.encode().unwrap();
        let split = bytes.len() - 2;
        let mut pending = bytes[..split].to_vec();
        assert!(next_mux_frame(&mut pending).await.unwrap().is_none());
        assert_eq!(pending.len(), split, "a partial frame must not be consumed");
        pending.extend_from_slice(&bytes[split..]);
        let decoded = next_mux_frame(&mut pending).await.unwrap().unwrap();
        assert_eq!(decoded, frame);
        assert!(pending.is_empty());
    }

    /// Two frames in one record are delivered one at a time, in order.
    #[tokio::test]
    async fn consecutive_mux_frames_are_delivered_in_order() {
        let mut pending = vless_mux::MuxFrame::open(1, "a.example", 80, b"one")
            .unwrap()
            .encode()
            .unwrap();
        pending.extend_from_slice(
            &vless_mux::MuxFrame::packet(1, "1.1.1.1", 53, b"two")
                .unwrap()
                .encode()
                .unwrap(),
        );
        let first = next_mux_frame(&mut pending).await.unwrap().unwrap();
        assert_eq!(first.payload, b"one");
        assert!(!first.is_udp());
        let second = next_mux_frame(&mut pending).await.unwrap().unwrap();
        assert!(second.is_udp());
        assert_eq!(second.address.as_deref(), Some("1.1.1.1"));
        assert_eq!(second.payload, b"two");
        assert!(pending.is_empty());
    }
}
