mod blake3_raw;
mod config;
mod dns;
mod router;
mod socks5;
mod vless_enc;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use clap::Parser;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::config::{Config, Inbound, Outbound, SocksAuth};
use crate::dns::DnsClient;
use crate::router::{Destination, Router};
use crate::socks5::{SocksCredential, SocksRequest, UDP_ASSOCIATE};
use crate::vless_enc::{ClientInstance, ServerInstance, Session, VlessRequest, COMMAND_TCP};

#[derive(Parser, Debug)]
#[command(name = "socks-vless", version, about = "SOCKS5 and Xray VLESS Encryption proxy")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// Path to the single YAML configuration.
    #[arg(short, long, global = true)]
    config: Option<std::path::PathBuf>,
    /// Parse and validate the configuration, then exit.
    #[arg(long, global = true)]
    check: bool,
}

#[derive(Parser, Debug)]
enum Command {
    /// Generate one VLESS ENC key pair and its share URI.
    Generate {
        #[arg(long, default_value = "mlkem768")]
        auth: String,
        #[arg(long, default_value = "xorpub")]
        appearance: String,
        #[arg(long, default_value = "600s")]
        ticket: String,
        #[arg(long, default_value = "0rtt")]
        rtt: String,
        #[arg(long, default_value = "")]
        server_padding: String,
        #[arg(long, default_value = "")]
        client_padding: String,
        #[arg(long, default_value = "server-address")]
        host: String,
        #[arg(long, default_value_t = 443)]
        port: u16,
        #[arg(long, default_value = "")]
        remark: String,
    },
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if let Some(Command::Generate { auth, appearance, ticket, rtt, server_padding, client_padding, host, port, remark }) = args.command {
        let generated = vless_enc::generate_keys(&auth, &appearance, &ticket, &rtt, &server_padding, &client_padding)?;
        let remark = if remark.is_empty() { port.to_string() } else { remark };
        println!("uuid={}", generated.uuid);
        println!("decryption={}", generated.decryption);
        println!("encryption={}", generated.encryption);
        println!("uri={}", vless_enc::share_uri(&generated.uuid, &host, port, &generated.encryption, "tcp", &remark));
        return Ok(());
    }
    let path = args.config.unwrap_or_else(config::default_path);
    let loaded = Config::load(&path)?;
    if args.check {
        println!("configuration is valid: {}", path.display());
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(&loaded.log.level))
        .with_target(false)
        .init();

    let config = Arc::new(loaded);
    let dns = Arc::new(DnsClient::new(&config.dns).await?);
    let router = Router::new(Arc::clone(&config));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = Vec::new();
    for inbound in config.inbounds.clone() {
        let dns = Arc::clone(&dns);
        let router = router.clone();
        let config = Arc::clone(&config);
        let mut shutdown = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(error) = serve_inbound(inbound, config, dns, router, &mut shutdown).await {
                error!(%error, "inbound stopped");
            }
        }));
    }
    tokio::select! {
        _ = tokio::signal::ctrl_c() => info!("received SIGINT, shutting down"),
        _ = terminate() => info!("received SIGTERM, shutting down"),
    }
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
            .expect("SIGTERM handler");
        signal.recv().await;
    }
    #[cfg(not(unix))]
    std::future::pending::<()>().await;
}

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
                SocksAuth::Password { username, password } => SocksCredential::Password { username, password },
            };
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    accepted = listener.accept() => {
                        let (stream, peer) = accepted?;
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
    let destination = Destination { host: request.host.clone(), port: request.port };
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
    let mut session = server.handshake(&mut client).await?;
    let header = session.read_record(&mut client).await?;
    let (request, consumed) = VlessRequest::decode(&header)?;
    if request.uuid != expected_uuid {
        return Err("VLESS UUID rejected".into());
    }
    if request.command != COMMAND_TCP && request.command != vless_enc::COMMAND_UDP {
        return Err("unsupported VLESS command".into());
    }
    let destination = Destination { host: request.address.clone(), port: request.port };
    let outbound = router.select(&inbound, &destination).clone();
    let mut remote = open_outbound(&outbound, &destination, &dns).await?;
    session.write_record(&mut client, &vless_enc::encode_response()).await?;
    if request.command == vless_enc::COMMAND_UDP {
        return relay_vless_xudp(client, session, request, header[consumed..].to_vec(), remote, &dns).await;
    }
    if consumed < header.len() {
        remote.write(&header[consumed..]).await?;
    }
    relay(ClientSide::Encrypted { stream: client, session }, remote).await
}

async fn relay_vless_xudp(
    mut client: TcpStream,
    mut session: Session,
    request: VlessRequest,
    initial: Vec<u8>,
    mut remote: RemoteLink,
    dns: &DnsClient,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    let target = match &remote {
        RemoteLink::Plain(_) => {
            let address = dns.resolve(&request.address).await?.into_iter().next().ok_or("DNS returned no UDP address")?;
            Some(SocketAddr::from((address, request.port)))
        }
        RemoteLink::Encrypted { .. } => None,
    };
    let mut pending = initial;
    let mut response = vec![0u8; 65_535];
    loop {
        while !pending.is_empty() {
            let (payload, consumed) = vless_enc::decode_xudp_packet(&pending)?;
            match &mut remote {
                RemoteLink::Plain(_) => { socket.send_to(&payload, target.unwrap()).await?; }
                RemoteLink::Encrypted { stream, session: remote_session } => {
                    remote_session.write_record(stream, &vless_enc::encode_xudp_packet(&payload)?).await?;
                }
            }
            pending.drain(..consumed);
        }
        tokio::select! {
            record = session.read_record(&mut client) => pending = record?,
            received = socket.recv(&mut response), if target.is_some() => {
                let size = received?;
                session.write_record(&mut client, &vless_enc::encode_xudp_packet(&response[..size])?).await?;
            }
            received = remote.read(), if target.is_none() => {
                let Some(record) = received? else { break };
                let mut packets = record;
                while !packets.is_empty() {
                    let (payload, consumed) = vless_enc::decode_xudp_packet(&packets)?;
                    session.write_record(&mut client, &vless_enc::encode_xudp_packet(&payload)?).await?;
                    packets.drain(..consumed);
                }
            }
        }
    }
    Ok(())
}

enum RemoteLink {
    Plain(TcpStream),
    Encrypted { stream: TcpStream, session: Session },
}

impl RemoteLink {
    async fn write(&mut self, bytes: &[u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        match self {
            Self::Plain(stream) => stream.write_all(bytes).await?,
            Self::Encrypted { stream, session } => session.write_record(stream, bytes).await?,
        }
        Ok(())
    }

    async fn read(&mut self) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
        let mut buffer = vec![0u8; 16 * 1024];
        let read = match self {
            Self::Plain(stream) => stream.read(&mut buffer).await?,
            Self::Encrypted { stream, session } => {
                let record = session.read_record(stream).await?;
                return Ok((!record.is_empty()).then_some(record));
            }
        };
        Ok((read > 0).then(|| { buffer.truncate(read); buffer }))
    }
}

async fn open_outbound(
    outbound: &Outbound,
    destination: &Destination,
    dns: &DnsClient,
) -> Result<RemoteLink, Box<dyn std::error::Error + Send + Sync>> {
    match outbound {
        Outbound::Direct(_) => Ok(RemoteLink::Plain(connect_direct(destination, dns).await?)),
        Outbound::VlessEnc(remote) => {
            let (stream, session) = connect_vless(remote, destination, dns).await?;
            Ok(RemoteLink::Encrypted { stream, session })
        }
    }
}

async fn connect_direct(destination: &Destination, dns: &DnsClient) -> Result<TcpStream, Box<dyn std::error::Error + Send + Sync>> {
    let addresses = dns.resolve(&destination.host).await?;
    let mut last = None;
    for address in addresses {
        match TcpStream::connect((address, destination.port)).await {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(last.map(|error| error.into()).unwrap_or_else(|| "DNS returned no address".into()))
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
            Err(error) => { last = Some(error.into()); continue; }
        };
        match instance.handshake(&mut stream).await {
            Ok(mut session) => {
                session.write_record(&mut stream, &VlessRequest::tcp(uuid, &destination.host, destination.port).encode()).await?;
                let response = session.read_record(&mut stream).await?;
                vless_enc::decode_response(&response)?;
                return Ok((stream, session));
            }
            Err(error) => last = Some(error.into()),
        }
    }
    Err(last.unwrap_or_else(|| "VLESS outbound connection failed".into()))
}

async fn relay(mut local: ClientSide, mut remote: RemoteLink) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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

enum ClientSide {
    Plain(TcpStream),
    Encrypted { stream: TcpStream, session: Session },
}

impl ClientSide {
    async fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        match self {
            Self::Plain(stream) => Ok(stream.read(buffer).await?),
            Self::Encrypted { stream, session } => Ok(session.read_some(stream, buffer).await?),
        }
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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
    let socket = UdpSocket::bind((control.local_addr()?.ip(), 0)).await?;
    socks5::reply_success(&mut control, socket.local_addr()?).await?;
    let expected = if request.host == "0.0.0.0" || request.host == "::" { peer } else { format!("{}:{}", request.host, request.port).parse()? };
    let mut client = None;
    let mut upstream = HashMap::<String, SocketAddr>::new();
    let mut reverse = HashMap::<SocketAddr, (String, u16)>::new();
    let mut buffer = vec![0u8; 65_535];
    loop {
        tokio::select! {
            _ = control.read_u8() => break,
            received = socket.recv_from(&mut buffer) => {
                let (size, from) = received?;
                if client.is_none() { client = Some(from); }
                if from == client.unwrap() {
                    if from.ip() != expected.ip() { continue; }
                    let (host, port, payload) = socks5::decode_udp_packet(&buffer[..size])?;
                    let destination = Destination { host: host.clone(), port };
                    match router.select(&inbound, &destination) {
                        Outbound::Direct(_) => relay_udp_direct(&socket, &dns, &host, port, &payload, &mut upstream, &mut reverse).await?,
                        Outbound::VlessEnc(remote) => relay_udp_xudp(&socket, from, remote, &dns, &host, port, &payload).await?,
                    }
                } else if let Some((host, port)) = reverse.get(&from).cloned() {
                    let packet = socks5::encode_udp_packet(&host, port, &buffer[..size]);
                    socket.send_to(&packet, client.unwrap()).await?;
                }
            }
        }
    }
    Ok(())
}

async fn relay_udp_direct(
    socket: &UdpSocket,
    dns: &DnsClient,
    host: &str,
    port: u16,
    payload: &[u8],
    upstream: &mut HashMap<String, SocketAddr>,
    reverse: &mut HashMap<SocketAddr, (String, u16)>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let key = format!("{host}:{port}");
    let address = if let Some(address) = upstream.get(&key).copied() {
        address
    } else {
        let address = dns.resolve(host).await?.into_iter().next().ok_or("DNS returned no UDP address")?;
        upstream.insert(key, SocketAddr::from((address, port)));
        reverse.insert(SocketAddr::from((address, port)), (host.to_owned(), port));
        SocketAddr::from((address, port))
    };
    socket.send_to(payload, address).await?;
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
    let destination = Destination { host: host.to_owned(), port };
    let (mut stream, mut session) = connect_vless(remote, &destination, dns).await?;
    let request = vless_enc::VlessRequest::udp(vless_enc::parse_uuid(&remote.uuid)?, host, port);
    session.write_record(&mut stream, &request.encode()).await?;
    session.write_record(&mut stream, &vless_enc::encode_xudp_packet(payload)?).await?;
    let response = session.read_record(&mut stream).await?;
    if response.first().copied().unwrap_or(1) != 0 { return Err("VLESS UDP response rejected".into()); }
    let mut incoming = session.read_record(&mut stream).await?;
    while !incoming.is_empty() {
        let (data, consumed) = vless_enc::decode_xudp_packet(&incoming)?;
        socket.send_to(&socks5::encode_udp_packet(host, port, &data), client).await?;
        incoming.drain(..consumed);
    }
    Ok(())
}


