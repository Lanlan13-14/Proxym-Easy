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
pub mod vless_enc;
pub mod vless_mux;
pub mod vless_tls;
pub mod vless_ws;

pub use config::Config;

use crate::config::{Inbound, Outbound, SocksAuth};
use crate::dns::DnsClient;
use crate::router::{Destination, Router};
use crate::socks5::{SocksCredential, SocksRequest, UDP_ASSOCIATE};
use crate::vless_enc::{ClientInstance, ServerInstance, Session, VlessRequest, COMMAND_TCP};
use rand::RngCore;
use std::collections::HashMap;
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

enum VlessTransport {
    Tcp(TcpStream),
    Tls(vless_tls::TlsStream<TcpStream>),
    Ws(vless_ws::WsStream<TcpStream>),
    Wss(vless_ws::WsStream<vless_tls::TlsStream<TcpStream>>),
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
        return serve_vless_mux(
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
    let mut remote = if request.command == vless_enc::COMMAND_UDP {
        open_udp_outbound_public(&outbound, &destination, &dns)
            .await
            .map_err(|e| format!("open UDP outbound: {e}"))?
    } else {
        open_outbound_public(&outbound, &destination, &dns).await?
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
            remote,
            &dns,
            &outbound,
        )
        .await;
    }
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

struct MuxChild {
    outgoing: tokio::sync::mpsc::Sender<MuxUplink>,
}

const MUX_CHILD_QUEUE: usize = 8;

enum MuxUplink {
    Data(Vec<u8>),
    End,
}

async fn serve_vless_mux<S>(
    client: S,
    session: Session,
    mut pending: Vec<u8>,
    dns: Arc<DnsClient>,
    router: Router,
    inbound: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::sync::mpsc;
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut reader_half, mut writer_half) = session.into_split();
    writer_half
        .write_record(&mut client_write, &vless_enc::encode_response())
        .await?;
    let mut children: HashMap<u16, MuxChild> = HashMap::new();
    let (events_tx, mut events_rx) = mpsc::channel::<(u16, Vec<u8>)>(MUX_CHILD_QUEUE);
    let (records_tx, mut records_rx) = mpsc::channel::<Vec<u8>>(MUX_CHILD_QUEUE);
    tokio::spawn(async move {
        let mut reader = vless_enc::RecordReader::new();
        loop {
            match reader_half
                .read_record_with(&mut client_read, &mut reader)
                .await
            {
                Ok(record) => {
                    if records_tx.send(record).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    loop {
        while let Some(frame) = next_mux_frame(&mut pending).await? {
            match frame.status {
                vless_mux::STATUS_NEW => {
                    if frame.network == Some(vless_mux::NETWORK_UDP) {
                        return Err("mux UDP is not implemented and is rejected".into());
                    }
                    if children.len() >= vless_mux::MAX_SESSIONS {
                        return Err("mux session limit reached".into());
                    }
                    if children.contains_key(&frame.session_id) {
                        return Err("mux session id is already open".into());
                    }
                    let address = frame.address.ok_or("mux target is missing")?;
                    let port = frame.port.ok_or("mux port is missing")?;
                    let destination = Destination {
                        host: address,
                        port,
                    };
                    let outbound = router.select(&inbound, &destination).clone();
                    let remote = open_outbound_public(&outbound, &destination, &dns).await?;
                    let (outgoing, incoming) = mpsc::channel::<MuxUplink>(MUX_CHILD_QUEUE);
                    if !frame.payload.is_empty()
                        && outgoing.try_send(MuxUplink::Data(frame.payload)).is_err()
                    {
                        return Err("mux session queue is full".into());
                    }
                    children.insert(
                        frame.session_id,
                        MuxChild {
                            outgoing: outgoing.clone(),
                        },
                    );
                    let events = events_tx.clone();
                    let id = frame.session_id;
                    tokio::spawn(async move {
                        drive_mux_child(id, remote, incoming, events).await;
                    });
                }
                vless_mux::STATUS_KEEP if frame.option & vless_mux::OPTION_DATA != 0 => {
                    let Some(child) = children.get(&frame.session_id) else {
                        continue;
                    };
                    if child
                        .outgoing
                        .try_send(MuxUplink::Data(frame.payload))
                        .is_err()
                    {
                        return Err("mux session queue is full".into());
                    }
                }
                vless_mux::STATUS_END => {
                    if let Some(child) = children.remove(&frame.session_id) {
                        let _ = child.outgoing.try_send(MuxUplink::End);
                    }
                }
                vless_mux::STATUS_KEEPALIVE | vless_mux::STATUS_KEEP => {}
                _ => return Err("unknown mux status".into()),
            }
        }
        tokio::select! {
            record = records_rx.recv() => {
                let Some(record) = record else { break };
                pending.extend(record);
            }
            event = events_rx.recv() => {
                let Some((id, bytes)) = event else { break };
                if bytes.is_empty() {
                    children.remove(&id);
                    let frame = vless_mux::MuxFrame::end(id, false);
                    writer_half
                        .write_record(&mut client_write, &frame.encode()?)
                        .await?;
                } else {
                    for chunk in bytes.chunks(vless_mux::MAX_PAYLOAD) {
                        let frame = vless_mux::MuxFrame::data(id, chunk)?;
                        writer_half
                            .write_record(&mut client_write, &frame.encode()?)
                            .await?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// One task owns the remote connection, so a blocked read cannot hold a lock
/// that the matching write needs.
async fn drive_mux_child(
    id: u16,
    mut remote: RemoteLink,
    mut incoming: tokio::sync::mpsc::Receiver<MuxUplink>,
    events: tokio::sync::mpsc::Sender<(u16, Vec<u8>)>,
) {
    loop {
        tokio::select! {
            uplink = incoming.recv() => {
                match uplink {
                    Some(MuxUplink::Data(bytes)) => {
                        if remote.write(&bytes).await.is_err() {
                            break;
                        }
                    }
                    Some(MuxUplink::End) | None => break,
                }
            }
            read = remote.read() => {
                match read {
                    Ok(Some(bytes)) if !bytes.is_empty() => {
                        if events.send((id, bytes)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }
    let _ = events.send((id, Vec::new())).await;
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
    mut client: S,
    mut session: Session,
    request: VlessRequest,
    initial: Vec<u8>,
    remote: RemoteLink,
    dns: &DnsClient,
    outbound: &Outbound,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match (outbound, remote) {
        (outbound, remote @ RemoteLink::Socks { .. }) => {
            let _ = outbound;
            relay_vless_to_socks_udp::<S>(client, session, request, initial, remote).await
        }
        (_, RemoteLink::Udp(socket)) => {
            relay_vless_direct_udp(client, session, request, initial, socket).await
        }
        (_, remote @ (RemoteLink::ShadowsocksUdp { .. } | RemoteLink::Hysteria2Udp { .. })) => {
            let _ = (dns, outbound);
            relay_vless_framed_udp(client, session, initial, remote).await
        }
        (
            Outbound::VlessEnc(upstream),
            RemoteLink::Encrypted {
                mut stream,
                session: mut remote_session,
            },
        ) => {
            let request_id = vless_enc::parse_uuid(&upstream.uuid)?;
            let encoded =
                vless_enc::VlessRequest::udp(request_id, &request.address, request.port).encode();
            let accepted = match &mut stream {
                VlessTransport::Tcp(stream) => {
                    remote_session.write_record(stream, &encoded).await?;
                    remote_session.read_record(stream).await?
                }
                VlessTransport::Tls(stream) => {
                    remote_session.write_record(stream, &encoded).await?;
                    remote_session.read_record(stream).await?
                }
                VlessTransport::Ws(stream) => {
                    remote_session.write_record(stream, &encoded).await?;
                    remote_session.read_record(stream).await?
                }
                VlessTransport::Wss(stream) => {
                    remote_session.write_record(stream, &encoded).await?;
                    remote_session.read_record(stream).await?
                }
            };
            if accepted.first().copied().unwrap_or(1) != 0 {
                return Err("VLESS UDP response rejected".into());
            }
            let mut pending = initial;
            loop {
                while !pending.is_empty() {
                    let (payload, consumed) = vless_enc::decode_xudp_packet(&pending)?;
                    let encoded = vless_enc::encode_xudp_packet(&payload)?;
                    match &mut stream {
                        VlessTransport::Tcp(stream) => {
                            remote_session.write_record(stream, &encoded).await?
                        }
                        VlessTransport::Tls(stream) => {
                            remote_session.write_record(stream, &encoded).await?
                        }
                        VlessTransport::Ws(stream) => {
                            remote_session.write_record(stream, &encoded).await?
                        }
                        VlessTransport::Wss(stream) => {
                            remote_session.write_record(stream, &encoded).await?
                        }
                    }
                    pending.drain(..consumed);
                }
                let response = tokio::select! {
                    record = session.read_record(&mut client) => {
                        pending = record?;
                        continue;
                    }
                    response = async {
                        match &mut stream {
                            VlessTransport::Tcp(stream) => remote_session.read_record(stream).await,
                            VlessTransport::Tls(stream) => remote_session.read_record(stream).await,
                            VlessTransport::Ws(stream) => remote_session.read_record(stream).await,
                            VlessTransport::Wss(stream) => remote_session.read_record(stream).await,
                        }
                    } => response?,
                };
                let (payload, consumed) = vless_enc::decode_xudp_packet(&response)?;
                if consumed != response.len() {
                    return Err("upstream XUDP response has an incomplete frame".into());
                }
                session
                    .write_record(&mut client, &vless_enc::encode_xudp_packet(&payload)?)
                    .await?;
            }
        }
        _ => {
            let _ = dns;
            Err("invalid UDP outbound state".into())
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

    async fn read(&mut self) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
        let mut buffer = vec![0u8; 16 * 1024];
        let read = match self {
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
            Self::Shadowsocks { stream, codec } => {
                let mut encrypted = vec![0u8; 16 * 1024];
                let read = stream.read(&mut encrypted).await?;
                if read == 0 {
                    return Ok(None);
                }
                let plain = codec.decode(&encrypted[..read])?;
                return Ok((!plain.is_empty()).then_some(plain));
            }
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

async fn relay_vless_framed_udp<S>(
    mut client: S,
    mut session: Session,
    mut pending: Vec<u8>,
    mut remote: RemoteLink,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        while !pending.is_empty() {
            let (payload, consumed) = vless_enc::decode_xudp_packet(&pending)?;
            remote.write(&payload).await?;
            pending.drain(..consumed);
        }
        tokio::select! {
            record = session.read_record(&mut client) => pending = record?,
            incoming = remote.read() => {
                let Some(payload) = incoming? else { continue };
                session
                    .write_record(&mut client, &vless_enc::encode_xudp_packet(&payload)?)
                    .await?;
            }
        }
    }
}

async fn relay_vless_direct_udp<S>(
    mut client: S,
    mut session: Session,
    _request: VlessRequest,
    mut pending: Vec<u8>,
    socket: UdpSocket,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut response = vec![0u8; 65_535];
    loop {
        while !pending.is_empty() {
            let (payload, consumed) = vless_enc::decode_xudp_packet(&pending)?;
            socket.send(&payload).await?;
            pending.drain(..consumed);
        }
        tokio::select! {
            record = session.read_record(&mut client) => pending = record?,
            size = socket.recv(&mut response) => session.write_record(&mut client, &vless_enc::encode_xudp_packet(&response[..size?])?).await?,
        }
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
            let (stream, session) = connect_vless_session(remote, dns).await?;
            Ok(RemoteLink::Encrypted { stream, session })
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

async fn relay_vless_to_socks_udp<S>(
    mut client: S,
    mut session: Session,
    request: VlessRequest,
    mut pending: Vec<u8>,
    mut remote: RemoteLink,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        while !pending.is_empty() {
            let (payload, consumed) = vless_enc::decode_xudp_packet(&pending)?;
            let RemoteLink::Socks { stream, peer, .. } = &mut remote else {
                return Err("expected SOCKS UDP outbound".into());
            };
            stream
                .send_to(
                    &socks5::encode_udp_packet(&request.address, request.port, &payload),
                    *peer,
                )
                .await?;
            pending.drain(..consumed);
        }
        tokio::select! {
            record = session.read_record(&mut client) => pending = record?,
            received = read_socks_udp(&mut remote) => {
                let Some((_, _, payload)) = received? else { continue };
                session.write_record(&mut client, &vless_enc::encode_xudp_packet(&payload)?).await?;
            }
        }
    }
}

async fn read_socks_udp(
    remote: &mut RemoteLink,
) -> Result<Option<(String, u16, Vec<u8>)>, Box<dyn std::error::Error + Send + Sync>> {
    let RemoteLink::Socks { stream, peer, .. } = remote else {
        return Ok(None);
    };
    let mut buffer = vec![0u8; 65_535];
    let (size, from) = stream.recv_from(&mut buffer).await?;
    if from.ip() != peer.ip() {
        return Ok(None);
    }
    let (host, port, payload) = socks5::decode_udp_packet(&buffer[..size])?;
    Ok(Some((host, port, payload)))
}

fn encode_mux_request(request: &VlessRequest) -> Vec<u8> {
    let mut out = Vec::with_capacity(19);
    out.push(vless_enc::VERSION);
    out.extend_from_slice(&request.uuid);
    out.push(0);
    out.push(vless_mux::COMMAND_MUX);
    out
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

async fn connect_vless_session(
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
    if outbound.mux {
        let request = VlessRequest {
            uuid,
            command: vless_mux::COMMAND_MUX,
            address: vless_mux::MUX_ADDRESS.to_owned(),
            port: 0,
        };
        let opened = vless_mux::MuxFrame::open(1, &destination.host, destination.port, b"")?;
        match &mut stream {
            VlessTransport::Tcp(stream) => {
                session
                    .write_record(stream, &encode_mux_request(&request))
                    .await?;
                vless_enc::decode_response(&session.read_record(stream).await?)?;
                session.write_record(stream, &opened.encode()?).await?;
            }
            VlessTransport::Tls(stream) => {
                session
                    .write_record(stream, &encode_mux_request(&request))
                    .await?;
                vless_enc::decode_response(&session.read_record(stream).await?)?;
                session.write_record(stream, &opened.encode()?).await?;
            }
            VlessTransport::Ws(stream) => {
                session
                    .write_record(stream, &encode_mux_request(&request))
                    .await?;
                vless_enc::decode_response(&session.read_record(stream).await?)?;
                session.write_record(stream, &opened.encode()?).await?;
            }
            VlessTransport::Wss(stream) => {
                session
                    .write_record(stream, &encode_mux_request(&request))
                    .await?;
                vless_enc::decode_response(&session.read_record(stream).await?)?;
                session.write_record(stream, &opened.encode()?).await?;
            }
        }
        return Ok((stream, session));
    }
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
    let socket = Arc::new(UdpSocket::bind((control.local_addr()?.ip(), 0)).await?);
    socks5::reply_success(&mut control, socket.local_addr()?).await?;
    let expected = if request.host == "0.0.0.0" || request.host == "::" {
        peer
    } else {
        format!("{}:{}", request.host, request.port).parse()?
    };
    let mut client = None;
    let mut upstream = HashMap::<String, Arc<UdpSocket>>::new();
    let mut buffer = vec![0u8; 65_535];
    loop {
        tokio::select! {
            result = control.read_u8() => { if result.is_err() { break; } }
            received = socket.recv_from(&mut buffer) => {
                let (size, from) = received?;
                debug!(%from, size, "received SOCKS UDP datagram");
                if client.is_none() { client = Some(from); }
                if from == client.unwrap() {
                    if from.ip() != expected.ip() { continue; }
                    let (host, port, payload) = socks5::decode_udp_packet(&buffer[..size])?;
                    let destination = Destination { host: host.clone(), port };
                    match router.select(&inbound, &destination) {
                        Outbound::Direct(_) => relay_udp_direct(Arc::clone(&socket), from, &dns, &host, port, &payload, &mut upstream).await?,
                        Outbound::Socks(remote) => relay_udp_socks(&socket, from, remote, &dns, &host, port, &payload).await?,
                        Outbound::VlessEnc(remote) => relay_udp_xudp(&socket, from, remote, &dns, &host, port, &payload).await?,
                        Outbound::Shadowsocks(remote) => protocol_runtime::relay_udp_shadowsocks(&socket, from, remote, &dns, &host, port, &payload).await?,
                        Outbound::Hysteria2(remote) => protocol_runtime::relay_udp_hysteria2(&socket, from, remote, &dns, &host, port, &payload).await?,
                    }
                }
            }
        }
    }
    Ok(())
}

async fn relay_udp_direct(
    _local: Arc<UdpSocket>,
    client: SocketAddr,
    dns: &DnsClient,
    host: &str,
    port: u16,
    payload: &[u8],
    upstream: &mut HashMap<String, Arc<UdpSocket>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let key = format!("{host}:{port}");
    if !upstream.contains_key(&key) {
        let address = dns
            .resolve(host)
            .await
            .map_err(|e| format!("UDP DNS failed: {e}"))?
            .into_iter()
            .next()
            .ok_or("DNS returned no UDP address")?;
        debug!(%host, port, %address, "resolved UDP target");
        let remote = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
        remote.connect(SocketAddr::from((address, port))).await?;
        let reply = UdpSocket::bind("0.0.0.0:0").await?;
        let remote_reply = Arc::clone(&remote);
        let host = host.to_owned();
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 65_535];
            while let Ok(size) = remote_reply.recv(&mut buffer).await {
                let packet = socks5::encode_udp_packet(&host, port, &buffer[..size]);
                if reply.send_to(&packet, client).await.is_err() {
                    break;
                }
            }
        });
        upstream.insert(key.clone(), remote);
    }
    upstream.get(&key).unwrap().send(payload).await?;
    Ok(())
}

async fn relay_udp_socks(
    socket: &UdpSocket,
    client: SocketAddr,
    remote: &config::SocksOutbound,
    dns: &DnsClient,
    host: &str,
    port: u16,
    payload: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if !remote.udp {
        return Err("SOCKS outbound UDP is disabled".into());
    }
    let mut link = connect_socks_udp(remote, dns).await?;
    let RemoteLink::Socks { stream, peer, .. } = &mut link else {
        return Err("SOCKS UDP outbound was not established".into());
    };
    stream
        .send_to(&socks5::encode_udp_packet(host, port, payload), *peer)
        .await?;
    let mut buffer = vec![0u8; 65_535];
    let (size, from) = stream.recv_from(&mut buffer).await?;
    if from.ip() != peer.ip() {
        return Ok(());
    }
    let (_, _, response) = socks5::decode_udp_packet(&buffer[..size])?;
    socket
        .send_to(&socks5::encode_udp_packet(host, port, &response), client)
        .await?;
    Ok(())
}

async fn relay_udp_xudp(
    socket: &UdpSocket,
    client: SocketAddr,
    remote: &config::VlessEncOutbound,
    dns: &DnsClient,
    host: &str,
    port: u16,
    payload: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (mut stream, mut session) = connect_vless_session(remote, dns).await?;
    let request = vless_enc::VlessRequest::udp(vless_enc::parse_uuid(&remote.uuid)?, host, port);
    let encoded_payload = vless_enc::encode_xudp_packet(payload)?;
    let response = match &mut stream {
        VlessTransport::Tcp(stream) => {
            session.write_record(stream, &request.encode()).await?;
            session.write_record(stream, &encoded_payload).await?;
            let response = session.read_record(stream).await?;
            (response, session.read_record(stream).await?)
        }
        VlessTransport::Tls(stream) => {
            session.write_record(stream, &request.encode()).await?;
            session.write_record(stream, &encoded_payload).await?;
            let response = session.read_record(stream).await?;
            (response, session.read_record(stream).await?)
        }
        VlessTransport::Ws(stream) => {
            session.write_record(stream, &request.encode()).await?;
            session.write_record(stream, &encoded_payload).await?;
            let response = session.read_record(stream).await?;
            (response, session.read_record(stream).await?)
        }
        VlessTransport::Wss(stream) => {
            session.write_record(stream, &request.encode()).await?;
            session.write_record(stream, &encoded_payload).await?;
            let response = session.read_record(stream).await?;
            (response, session.read_record(stream).await?)
        }
    };
    if response.0.first().copied().unwrap_or(1) != 0 {
        return Err("VLESS UDP response rejected".into());
    }
    let mut incoming = response.1;
    while !incoming.is_empty() {
        let (data, consumed) = vless_enc::decode_xudp_packet(&incoming)?;
        socket
            .send_to(&socks5::encode_udp_packet(host, port, &data), client)
            .await?;
        incoming.drain(..consumed);
    }
    Ok(())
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
