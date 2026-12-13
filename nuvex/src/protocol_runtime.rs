//! Listeners and dialers for Shadowsocks and Hysteria2.
//!
//! Framing stays in `shadowsocks` and `hysteria2`. This module reads sockets,
//! selects an outbound, and copies bytes or datagrams.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use rand::RngCore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;

use crate::config::{Hysteria2Inbound, Hysteria2Outbound, ShadowsocksInbound, ShadowsocksOutbound};
use crate::dns::DnsClient;
use crate::router::{Destination, Router};
use crate::{hysteria2, shadowsocks};

type RuntimeError = Box<dyn std::error::Error + Send + Sync>;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or(0)
}

fn random_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes
}

fn parse_key(method: shadowsocks::Method, password: &str) -> Result<Vec<u8>, String> {
    if method.is_2022() {
        let key = base64::engine::general_purpose::STANDARD
            .decode(password)
            .map_err(|error| format!("invalid Shadowsocks 2022 key: {error}"))?;
        if key.len() != method.key_len() {
            return Err(format!(
                "Shadowsocks 2022 key must decode to {} bytes",
                method.key_len()
            ));
        }
        Ok(key)
    } else {
        Ok(shadowsocks::evp_bytes_to_key(
            password.as_bytes(),
            method.key_len(),
        ))
    }
}

pub async fn serve_shadowsocks(
    inbound: ShadowsocksInbound,
    _config: Arc<crate::Config>,
    dns: Arc<DnsClient>,
    router: Router,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), RuntimeError> {
    let method = shadowsocks::Method::parse(&inbound.method)?;
    let key = parse_key(method, &inbound.password)?;
    let listener = TcpListener::bind((inbound.listen.as_str(), inbound.port)).await?;
    tracing::info!(tag = %inbound.tag, local = %listener.local_addr()?, "Shadowsocks inbound listening");
    let udp = UdpSocket::bind((inbound.listen.as_str(), inbound.port)).await?;
    let udp_dns = Arc::clone(&dns);
    let udp_router = router.clone();
    let udp_tag = inbound.tag.clone();
    let udp_key = key.clone();
    let mut udp_shutdown = shutdown.clone();
    tokio::spawn(async move {
        if let Err(error) = serve_shadowsocks_udp(
            udp,
            udp_tag,
            method,
            udp_key,
            udp_dns,
            udp_router,
            &mut udp_shutdown,
        )
        .await
        {
            tracing::warn!(%error, "Shadowsocks UDP inbound stopped");
        }
    });
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let dns = Arc::clone(&dns);
                let router = router.clone();
                let tag = inbound.tag.clone();
                let key = key.clone();
                tokio::spawn(async move {
                    if let Err(error) = accept_shadowsocks_tcp(stream, tag, method, key, dns, router).await {
                        tracing::warn!(%error, "Shadowsocks TCP connection closed");
                    }
                });
            }
        }
    }
    Ok(())
}

async fn accept_shadowsocks_tcp(
    mut stream: TcpStream,
    inbound: String,
    method: shadowsocks::Method,
    key: Vec<u8>,
    dns: Arc<DnsClient>,
    router: Router,
) -> Result<(), RuntimeError> {
    let response_salt = random_bytes(method.salt_len());
    let mut codec = shadowsocks::TcpServerCodec::new(method, &key, &response_salt, now_secs())?;
    let mut buffer = vec![0u8; 16 * 1024];
    let opened = loop {
        let size = stream.read(&mut buffer).await?;
        if size == 0 {
            return Err("Shadowsocks client closed before its request".into());
        }
        if let Some(opened) = codec.push(&buffer[..size])? {
            break opened;
        }
    };
    let destination = Destination {
        host: opened.target.host,
        port: opened.target.port,
    };
    let outbound = router.select(&inbound, &destination).clone();
    let mut remote = crate::open_outbound_public(&outbound, &destination, &dns).await?;
    if !opened.initial_payload.is_empty() {
        remote.write(&opened.initial_payload).await?;
    }
    stream
        .write_all(&codec.encode_response(now_secs(), &[])?)
        .await?;
    loop {
        tokio::select! {
            biased;
            read = stream.read(&mut buffer) => {
                let size = read?;
                if size == 0 { break; }
                codec.push(&buffer[..size])?;
                let plain = codec.decode()?;
                if !plain.is_empty() { remote.write(&plain).await?; }
            }
            incoming = remote.read() => match incoming? {
                Some(bytes) => stream.write_all(&codec.encode(&bytes)?).await?,
                None => break,
            }
        }
    }
    Ok(())
}

async fn serve_shadowsocks_udp(
    socket: UdpSocket,
    inbound: String,
    method: shadowsocks::Method,
    key: Vec<u8>,
    dns: Arc<DnsClient>,
    router: Router,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), RuntimeError> {
    let mut peers = HashMap::<SocketAddr, shadowsocks::UdpCipher>::new();
    let mut buffer = vec![0u8; 65_535];
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            received = socket.recv_from(&mut buffer) => {
                let (size, peer) = received?;
                if !peers.contains_key(&peer) {
                    if peers.len() >= 4096 { continue; }
                    let mut client_id = [0u8; 8];
                    let mut server_id = [0u8; 8];
                    rand::thread_rng().fill_bytes(&mut client_id);
                    rand::thread_rng().fill_bytes(&mut server_id);
                    peers.insert(peer, shadowsocks::UdpCipher::new(method, &key, client_id, server_id)?);
                }
                let cipher = peers.get_mut(&peer).expect("inserted");
                let message = match cipher.decrypt(&buffer[..size], true, now_secs()) {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::debug!(%error, "dropped Shadowsocks UDP datagram");
                        continue;
                    }
                };
                let destination = Destination { host: message.target.host, port: message.target.port };
                let outbound = router.select(&inbound, &destination).clone();
                let mut remote = crate::open_udp_outbound_public(&outbound, &destination, &dns).await?;
                remote.write(&message.payload).await?;
                if let Some(response) = remote.read().await? {
                    let salt = random_bytes(method.salt_len());
                    let nonce = random_bytes(24);
                    let packet = cipher.encrypt_response(now_secs(), &destination.host, destination.port, &[], &response, &salt, &nonce)?;
                    socket.send_to(&packet, peer).await?;
                }
            }
        }
    }
    Ok(())
}

pub async fn connect_shadowsocks(
    outbound: &ShadowsocksOutbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<crate::RemoteLink, RuntimeError> {
    let method = shadowsocks::Method::parse(&outbound.method)?;
    let key = parse_key(method, &outbound.password)?;
    let mut last = None;
    for address in dns.resolve(&outbound.address).await? {
        match TcpStream::connect((address, outbound.port)).await {
            Ok(mut stream) => {
                let salt = random_bytes(method.salt_len());
                let mut codec = shadowsocks::TcpClientCodec::new(method, &key, &salt)?;
                let padding = vec![0u8; 1];
                let opening = codec.open_request(
                    now_secs(),
                    &destination.host,
                    destination.port,
                    &padding,
                    &[],
                )?;
                stream.write_all(&opening).await?;
                return Ok(crate::RemoteLink::shadowsocks(stream, codec));
            }
            Err(error) => last = Some(error),
        }
    }
    Err(last
        .map(|error| error.into())
        .unwrap_or_else(|| "Shadowsocks outbound is unreachable".into()))
}

pub async fn connect_shadowsocks_udp(
    outbound: &ShadowsocksOutbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<crate::RemoteLink, RuntimeError> {
    let method = shadowsocks::Method::parse(&outbound.method)?;
    let key = parse_key(method, &outbound.password)?;
    let address = dns
        .resolve(&outbound.address)
        .await?
        .into_iter()
        .next()
        .ok_or("Shadowsocks DNS returned no address")?;
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    socket
        .connect(SocketAddr::from((address, outbound.port)))
        .await?;
    let mut server_id = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut client_id);
    rand::thread_rng().fill_bytes(&mut server_id);
    let cipher = shadowsocks::UdpCipher::new(method, &key, client_id, server_id)?;
    Ok(crate::RemoteLink::shadowsocks_udp(
        socket,
        cipher,
        destination.host.clone(),
        destination.port,
        method.salt_len(),
    ))
}

pub async fn relay_udp_shadowsocks(
    local: &UdpSocket,
    client: SocketAddr,
    outbound: &ShadowsocksOutbound,
    dns: &DnsClient,
    host: &str,
    port: u16,
    payload: &[u8],
) -> Result<(), RuntimeError> {
    let destination = Destination {
        host: host.to_owned(),
        port,
    };
    let mut remote = connect_shadowsocks_udp(outbound, &destination, dns).await?;
    remote.write(payload).await?;
    if let Some(response) = remote.read().await? {
        local
            .send_to(
                &crate::socks5::encode_udp_packet(host, port, &response),
                client,
            )
            .await?;
    }
    Ok(())
}

pub async fn serve_hysteria2(
    inbound: Hysteria2Inbound,
    _config: Arc<crate::Config>,
    dns: Arc<DnsClient>,
    router: Router,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), RuntimeError> {
    let listen = format!("{}:{}", inbound.listen, inbound.port).parse::<SocketAddr>()?;
    let certificate = std::fs::read(&inbound.certificate)?;
    let private_key = std::fs::read(&inbound.private_key)?;
    let server =
        hysteria2::bind_server(listen, &certificate, &private_key, &inbound.password).await?;
    tracing::info!(tag = %inbound.tag, %listen, "Hysteria2 inbound listening");
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = server.accept() => {
                let connection = accepted?;
                let dns = Arc::clone(&dns);
                let router = router.clone();
                let tag = inbound.tag.clone();
                tokio::spawn(async move {
                    if let Err(error) = accept_hysteria2(connection, tag, dns, router).await {
                        tracing::warn!(%error, "Hysteria2 connection closed");
                    }
                });
            }
        }
    }
    Ok(())
}

async fn accept_hysteria2(
    connection: hysteria2::Hy2Connection,
    inbound: String,
    dns: Arc<DnsClient>,
    router: Router,
) -> Result<(), RuntimeError> {
    loop {
        match connection.accept().await? {
            hysteria2::Accepted::Tcp {
                host,
                port,
                mut stream,
            } => {
                let dns = Arc::clone(&dns);
                let router = router.clone();
                let inbound = inbound.clone();
                tokio::spawn(async move {
                    if let Err(error) =
                        relay_hysteria2_tcp(stream, host, port, inbound, dns, router).await
                    {
                        tracing::warn!(%error, "Hysteria2 TCP stream closed");
                    }
                });
            }
            hysteria2::Accepted::Udp { association } => {
                let dns = Arc::clone(&dns);
                let router = router.clone();
                let inbound = inbound.clone();
                tokio::spawn(async move {
                    if let Err(error) = relay_hysteria2_udp(association, inbound, dns, router).await
                    {
                        tracing::warn!(%error, "Hysteria2 UDP association closed");
                    }
                });
            }
        }
    }
}

async fn relay_hysteria2_tcp(
    mut stream: hysteria2::ServerTcp,
    host: String,
    port: u16,
    inbound: String,
    dns: Arc<DnsClient>,
    router: Router,
) -> Result<(), RuntimeError> {
    let destination = Destination { host, port };
    let outbound = router.select(&inbound, &destination).clone();
    let mut remote = crate::open_outbound_public(&outbound, &destination, &dns).await?;
    stream.respond(true, "Connected").await?;
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        tokio::select! {
            read = stream.read(&mut buffer) => {
                let size = read?;
                if size == 0 { break; }
                remote.write(&buffer[..size]).await?;
            }
            incoming = remote.read() => match incoming? {
                Some(bytes) => stream.write_all(&bytes).await?,
                None => break,
            }
        }
    }
    Ok(())
}

async fn relay_hysteria2_udp(
    association: hysteria2::ServerUdp,
    inbound: String,
    dns: Arc<DnsClient>,
    router: Router,
) -> Result<(), RuntimeError> {
    loop {
        let datagram = association.recv().await?;
        let (host, port) = hysteria2::split_host_port(&datagram.address)?;
        let destination = Destination { host, port };
        let outbound = router.select(&inbound, &destination).clone();
        let mut remote = crate::open_udp_outbound_public(&outbound, &destination, &dns).await?;
        remote.write(&datagram.data).await?;
        if let Some(response) = remote.read().await? {
            association.send(&response).await?;
        }
    }
}

async fn connect_hysteria2_client(
    outbound: &Hysteria2Outbound,
    dns: &DnsClient,
) -> Result<hysteria2::Hy2Client, RuntimeError> {
    let address = dns
        .resolve(&outbound.address)
        .await?
        .into_iter()
        .next()
        .ok_or("Hysteria2 DNS returned no address")?;
    Ok(hysteria2::connect_client(
        SocketAddr::from((address, outbound.port)).to_string(),
        &outbound.server_name,
        &outbound.password,
        None,
    )
    .await?)
}

pub async fn connect_hysteria2(
    outbound: &Hysteria2Outbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<crate::RemoteLink, RuntimeError> {
    let client = connect_hysteria2_client(outbound, dns).await?;
    let stream = client.open_tcp(&destination.host, destination.port).await?;
    Ok(crate::RemoteLink::hysteria2(stream))
}

pub async fn connect_hysteria2_udp(
    outbound: &Hysteria2Outbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<crate::RemoteLink, RuntimeError> {
    let client = connect_hysteria2_client(outbound, dns).await?;
    let association = client.open_udp().await?;
    Ok(crate::RemoteLink::hysteria2_udp(
        association,
        destination.host.clone(),
        destination.port,
    ))
}

pub async fn relay_udp_hysteria2(
    local: &UdpSocket,
    client: SocketAddr,
    outbound: &Hysteria2Outbound,
    dns: &DnsClient,
    host: &str,
    port: u16,
    payload: &[u8],
) -> Result<(), RuntimeError> {
    let destination = Destination {
        host: host.to_owned(),
        port,
    };
    let mut remote = connect_hysteria2_udp(outbound, &destination, dns).await?;
    remote.write(payload).await?;
    if let Some(response) = remote.read().await? {
        local
            .send_to(
                &crate::socks5::encode_udp_packet(host, port, &response),
                client,
            )
            .await?;
    }
    Ok(())
}
