pub mod blake3_raw;
pub mod config;
pub mod dns;
pub mod router;
pub mod socks5;
pub mod tui;
pub mod vless_enc;

pub use config::Config;

use crate::config::{Inbound, Outbound, SocksAuth};
use crate::dns::DnsClient;
use crate::router::{Destination, Router};
use crate::socks5::{SocksCredential, SocksRequest, UDP_ASSOCIATE};
use crate::vless_enc::{ClientInstance, ServerInstance, Session, VlessRequest, COMMAND_TCP};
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
                        tokio::spawn(async move {
                            if let Err(error) = handle_vless(stream, peer, tag, uuid, server, dns, router, config).await {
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
    match open_outbound(&outbound, &destination, &dns).await {
        Ok(remote) => {
            let bound = client.local_addr()?;
            socks5::reply_success(&mut client, bound).await?;
            relay(ClientSide::Plain(client), remote).await?;
        }
        Err(error) => {
            let _ = socks5::reply_failure(&mut client).await;
            return Err(error);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_vless(
    mut client: TcpStream,
    _peer: SocketAddr,
    inbound: String,
    expected_uuid: [u8; 16],
    server: Arc<ServerInstance>,
    dns: Arc<DnsClient>,
    router: Router,
    _config: Arc<Config>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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
    if request.command != COMMAND_TCP && request.command != vless_enc::COMMAND_UDP {
        return Err("unsupported VLESS command".into());
    }
    let destination = Destination {
        host: request.address.clone(),
        port: request.port,
    };
    let outbound = router.select(&inbound, &destination).clone();
    let mut remote = if request.command == vless_enc::COMMAND_UDP {
        open_udp_outbound(&outbound, &destination, &dns)
            .await
            .map_err(|e| format!("open UDP outbound: {e}"))?
    } else {
        open_outbound(&outbound, &destination, &dns).await?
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

async fn relay_vless_xudp(
    mut client: TcpStream,
    mut session: Session,
    request: VlessRequest,
    initial: Vec<u8>,
    remote: RemoteLink,
    dns: &DnsClient,
    outbound: &Outbound,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match (outbound, remote) {
        (outbound, remote @ RemoteLink::Socks { .. }) => {
            let _ = outbound;
            relay_vless_to_socks_udp(client, session, request, initial, remote).await
        }
        (_, RemoteLink::Udp(socket)) => {
            relay_vless_direct_udp(client, session, request, initial, socket).await
        }
        (
            Outbound::VlessEnc(upstream),
            RemoteLink::Encrypted {
                mut stream,
                session: mut remote_session,
            },
        ) => {
            let request_id = vless_enc::parse_uuid(&upstream.uuid)?;
            remote_session
                .write_record(
                    &mut stream,
                    &vless_enc::VlessRequest::udp(request_id, &request.address, request.port)
                        .encode(),
                )
                .await?;
            if remote_session
                .read_record(&mut stream)
                .await?
                .first()
                .copied()
                .unwrap_or(1)
                != 0
            {
                return Err("VLESS UDP response rejected".into());
            }
            let mut pending = initial;
            loop {
                while !pending.is_empty() {
                    let (payload, consumed) = vless_enc::decode_xudp_packet(&pending)?;
                    remote_session
                        .write_record(&mut stream, &vless_enc::encode_xudp_packet(&payload)?)
                        .await?;
                    pending.drain(..consumed);
                }
                tokio::select! {
                    record = session.read_record(&mut client) => pending = record?,
                    response = remote_session.read_record(&mut stream) => {
                        let response = response?;
                        let (payload, consumed) = vless_enc::decode_xudp_packet(&response)?;
                        if consumed != response.len() {
                            return Err("upstream XUDP response has an incomplete frame".into());
                        }
                        session.write_record(&mut client, &vless_enc::encode_xudp_packet(&payload)?).await?;
                    }
                }
            }
        }
        _ => {
            let _ = dns;
            Err("invalid UDP outbound state".into())
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum RemoteLink {
    Plain(TcpStream),
    Udp(UdpSocket),
    Socks {
        stream: UdpSocket,
        _relay: TcpStream,
        peer: SocketAddr,
    },
    Encrypted {
        stream: TcpStream,
        session: Session,
    },
}

impl RemoteLink {
    async fn write(
        &mut self,
        bytes: &[u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        match self {
            Self::Plain(stream) => stream.write_all(bytes).await?,
            Self::Udp(_) | Self::Socks { .. } => {
                return Err("TCP bytes cannot be written to a UDP outbound".into())
            }
            Self::Encrypted { stream, session } => session.write_record(stream, bytes).await?,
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
                let record = session.read_record(stream).await?;
                return Ok((!record.is_empty()).then_some(record));
            }
        };
        Ok((read > 0).then(|| {
            buffer.truncate(read);
            buffer
        }))
    }
}

async fn relay_vless_direct_udp(
    mut client: TcpStream,
    mut session: Session,
    _request: VlessRequest,
    mut pending: Vec<u8>,
    socket: UdpSocket,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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

async fn open_udp_outbound(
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
    }
}

async fn open_outbound(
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

async fn relay_vless_to_socks_udp(
    mut client: TcpStream,
    mut session: Session,
    request: VlessRequest,
    mut pending: Vec<u8>,
    mut remote: RemoteLink,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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

async fn connect_vless_session(
    outbound: &crate::config::VlessEncOutbound,
    dns: &DnsClient,
) -> Result<(TcpStream, Session), Box<dyn std::error::Error + Send + Sync>> {
    let spec = vless_enc::parse_encryption(&outbound.encryption, true)?;
    let instance = ClientInstance::new(&spec)?;
    let addresses = dns.resolve(&outbound.address).await?;
    let mut last: Option<Box<dyn std::error::Error + Send + Sync>> = None;
    for address in addresses {
        let mut stream = match TcpStream::connect((address, outbound.port)).await {
            Ok(stream) => stream,
            Err(error) => {
                last = Some(error.into());
                continue;
            }
        };
        match instance.handshake(&mut stream).await {
            Ok(session) => return Ok((stream, session)),
            Err(error) => last = Some(error.into()),
        }
    }
    Err(last.unwrap_or_else(|| "VLESS outbound connection failed".into()))
}

async fn connect_vless(
    outbound: &crate::config::VlessEncOutbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<(TcpStream, Session), Box<dyn std::error::Error + Send + Sync>> {
    let spec = vless_enc::parse_encryption(&outbound.encryption, true)?;
    let instance = ClientInstance::new(&spec)?;
    let uuid = vless_enc::parse_uuid(&outbound.uuid)?;
    let addresses = dns.resolve(&outbound.address).await?;
    let mut last: Option<Box<dyn std::error::Error + Send + Sync>> = None;
    for address in addresses {
        let mut stream = match TcpStream::connect((address, outbound.port)).await {
            Ok(stream) => stream,
            Err(error) => {
                last = Some(error.into());
                continue;
            }
        };
        match instance.handshake(&mut stream).await {
            Ok(mut session) => {
                session
                    .write_record(
                        &mut stream,
                        &VlessRequest::tcp(uuid, &destination.host, destination.port).encode(),
                    )
                    .await?;
                let response = session.read_record(&mut stream).await?;
                vless_enc::decode_response(&response)?;
                return Ok((stream, session));
            }
            Err(error) => last = Some(error.into()),
        }
    }
    Err(last.unwrap_or_else(|| "VLESS outbound connection failed".into()))
}

async fn relay(
    mut local: ClientSide,
    mut remote: RemoteLink,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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
enum ClientSide {
    Plain(TcpStream),
    Encrypted { stream: TcpStream, session: Session },
}

impl ClientSide {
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
    session.write_record(&mut stream, &request.encode()).await?;
    session
        .write_record(&mut stream, &vless_enc::encode_xudp_packet(payload)?)
        .await?;
    let response = session.read_record(&mut stream).await?;
    if response.first().copied().unwrap_or(1) != 0 {
        return Err("VLESS UDP response rejected".into());
    }
    let mut incoming = session.read_record(&mut stream).await?;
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
    let router = Router::new(Arc::new(config.clone()));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = Vec::new();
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
