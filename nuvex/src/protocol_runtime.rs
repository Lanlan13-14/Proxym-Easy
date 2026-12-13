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
    // One cipher per client, owned only by this loop. It is kept for as long
    // as the client is active, so its session id and packet counters are never
    // reset while the same client may still reuse them.
    let mut peers: HashMap<SocketAddr, (shadowsocks::UdpCipher, std::time::Instant)> =
        HashMap::new();
    let (mut pairs, mut replies) = crate::udp_runtime::Pairs::new();
    let mut buffer = vec![0u8; 65_535];
    let mut sweep = crate::udp_runtime::sweep_interval();
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            received = socket.recv_from(&mut buffer) => {
                let (size, peer) = received?;
                if !peers.contains_key(&peer) {
                    if peers.len() >= crate::udp_runtime::MAX_SESSIONS {
                        continue;
                    }
                    let mut client_id = [0u8; 8];
                    let mut server_id = [0u8; 8];
                    rand::thread_rng().fill_bytes(&mut client_id);
                    rand::thread_rng().fill_bytes(&mut server_id);
                    let cipher = shadowsocks::UdpCipher::new(method, &key, client_id, server_id)?;
                    peers.insert(peer, (cipher, std::time::Instant::now()));
                }
                let (cipher, last) = peers.get_mut(&peer).expect("just inserted");
                *last = std::time::Instant::now();
                let message = match cipher.decrypt(&buffer[..size], true, now_secs()) {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::debug!(%error, "dropped Shadowsocks UDP datagram");
                        continue;
                    }
                };
                let destination = Destination {
                    host: message.target.host.clone(),
                    port: message.target.port,
                };
                if !pairs.send(peer, &destination.host, destination.port, &message.payload) {
                    // Route through the association's own outbound, exactly like
                    // a TCP request from the same inbound. Dialing happens in
                    // the pair's task, so this loop never waits on DNS/a target.
                    let outbound = router.select(&inbound, &destination).clone();
                    let dns = Arc::clone(&dns);
                    pairs.open(
                        peer,
                        destination.host.clone(),
                        destination.port,
                        message.payload,
                        move |host, port| dial_udp_uplink(outbound, dns, host, port),
                    );
                }
            }
            reply = crate::udp_runtime::next_event(&mut replies, &mut sweep) => {
                if let Some(reply) = reply {
                    let Some((cipher, last)) = peers.get_mut(&reply.client) else {
                        continue;
                    };
                    *last = std::time::Instant::now();
                    let salt = random_bytes(method.salt_len());
                    let nonce = random_bytes(24);
                    match cipher.encrypt_response(
                        now_secs(),
                        &reply.host,
                        reply.port,
                        &[],
                        &reply.payload,
                        &salt,
                        &nonce,
                    ) {
                        Ok(packet) => {
                            let _ = socket.send_to(&packet, reply.client).await;
                        }
                        Err(error) => tracing::debug!(%error, "dropped Shadowsocks UDP reply"),
                    }
                } else {
                    pairs.sweep();
                    // A cipher is dropped only once the client has no live
                    // pair and has been silent, so counters never restart
                    // under a session id the client still expects.
                    peers.retain(|peer, (_, last)| {
                        pairs.keys().any(|(client, _, _)| client == peer)
                            || last.elapsed() < crate::udp_runtime::IDLE
                    });
                }
            }
        }
    }
    Ok(())
}

/// Dials one Shadowsocks UDP upstream for a pair.
async fn dial_ss_udp(
    remote: &ShadowsocksOutbound,
    dns: &DnsClient,
    destination: &Destination,
) -> Result<crate::udp_runtime::Uplink, String> {
    let link = connect_shadowsocks_udp(remote, destination, dns)
        .await
        .map_err(|error| error.to_string())?;
    let crate::RemoteLink::ShadowsocksUdp {
        socket,
        cipher,
        salt_len,
        ..
    } = link
    else {
        return Err("Shadowsocks UDP outbound was not established".into());
    };
    let server = socket.peer_addr().map_err(|error| error.to_string())?;
    Ok(crate::udp_runtime::Uplink::Shadowsocks {
        server,
        local: Arc::new(socket),
        cipher,
        salt_len,
    })
}

pub(crate) async fn connect_shadowsocks(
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

pub(crate) async fn connect_shadowsocks_udp(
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
    let mut client_id = [0u8; 8];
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
            hysteria2::Accepted::Tcp { host, port, stream } => {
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
    // One Hysteria2 UDP session maps to one target. Upstreams are keyed by
    // that target and retained, so a reply for one target never blocks or
    // gets consumed by another.
    let (mut pairs, mut replies) = crate::udp_runtime::Pairs::new();
    let session = association.session_id();
    let session_addr =
        std::net::SocketAddr::from(([0u8, 0, 0, 0], u16::try_from(session & 0xffff).unwrap_or(0)));
    let mut sweep = crate::udp_runtime::sweep_interval();
    loop {
        tokio::select! {
            datagram = association.recv() => {
                let datagram = datagram?;
                let (host, port) = hysteria2::split_host_port(&datagram.address)?;
                if !pairs.send(session_addr, &host, port, &datagram.data) {
                    let destination = Destination { host: host.clone(), port };
                    let outbound = router.select(&inbound, &destination).clone();
                    let dns = Arc::clone(&dns);
                    pairs.open(
                        session_addr,
                        host.clone(),
                        port,
                        datagram.data,
                        move |host, port| dial_udp_uplink(outbound, dns, host, port),
                    );
                }
            }
            reply = crate::udp_runtime::next_event(&mut replies, &mut sweep) => {
                if let Some(reply) = reply {
                    // `ServerUdp::send` addresses the session's own target.
                    association.send(&reply.payload).await?;
                } else {
                    pairs.sweep();
                }
            }
        }
    }
}

/// Dials any supported UDP upstream for one pair. Framed transports are not
/// reused across pairs because they carry a single fixed target.
async fn dial_udp_uplink(
    outbound: crate::config::Outbound,
    dns: Arc<DnsClient>,
    host: String,
    port: u16,
) -> Result<crate::udp_runtime::Uplink, String> {
    let destination = Destination { host, port };
    match &outbound {
        crate::config::Outbound::Direct(_) => {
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
                .connect(std::net::SocketAddr::from((address, destination.port)))
                .await
                .map_err(|error| error.to_string())?;
            Ok(crate::udp_runtime::Uplink::Direct(Arc::new(remote)))
        }
        crate::config::Outbound::Shadowsocks(ss) => dial_ss_udp(ss, &dns, &destination).await,
        crate::config::Outbound::Hysteria2(remote) => {
            let link = connect_hysteria2_udp(remote, &destination, &dns)
                .await
                .map_err(|error| error.to_string())?;
            let crate::RemoteLink::Hysteria2Udp { association, .. } = link else {
                return Err("Hysteria2 UDP outbound was not established".into());
            };
            Ok(crate::udp_runtime::Uplink::Hysteria2(association))
        }
        crate::config::Outbound::Socks(_) | crate::config::Outbound::VlessEnc(_) => {
            Err("this UDP upstream is not dialed by the Shadowsocks relay".into())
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

pub(crate) async fn connect_hysteria2(
    outbound: &Hysteria2Outbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<crate::RemoteLink, RuntimeError> {
    let client = connect_hysteria2_client(outbound, dns).await?;
    let stream = client.open_tcp(&destination.host, destination.port).await?;
    Ok(crate::RemoteLink::hysteria2(stream))
}

pub(crate) async fn connect_hysteria2_udp(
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
