use socks_vless::config::Config;
use socks_vless::router::Destination;
use socks_vless::socks5;
use socks_vless::vless_enc::{self, ClientInstance};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

const UUID: &str = "11111111-1111-4111-8111-111111111111";
const SERVER: &str = "mlkem768x25519plus.xorpub.600s.tAz9-TEQfenWHNhiRfhv1wrJ3WJANcXoiVSH_9aitxA";
const CLIENT: &str = "mlkem768x25519plus.xorpub.0rtt.cnTZEsFNM3ZVVP0wsuk3aFH5AZe6Dwe5S4Od1uuZB0Y";

#[tokio::test]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("--child") {
        child().await;
        return;
    }
    for (inbound, outbound) in [
        ("socks", "direct"),
        ("socks", "socks"),
        ("socks", "vless"),
        ("vless", "direct"),
        ("vless", "socks"),
        ("vless", "vless"),
    ] {
        run(inbound, outbound, false).await;
        run(inbound, outbound, true).await;
        println!("{inbound}->{outbound}: tcp+udp ok");
    }
}

async fn run(inbound: &str, outbound: &str, udp: bool) {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp_target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = if udp {
        udp_target.local_addr().unwrap().port()
    } else {
        tcp.local_addr().unwrap().port()
    };
    if udp {
        tokio::spawn(async move {
            let mut b = [0u8; 16];
            let (n, from) = udp_target.recv_from(&mut b).await.unwrap();
            udp_target.send_to(&b[..n], from).await.unwrap();
        });
    } else {
        tokio::spawn(async move {
            let (mut s, _) = tcp.accept().await.unwrap();
            let mut b = [0u8; 4];
            s.read_exact(&mut b).await.unwrap();
            s.write_all(&b).await.unwrap();
        });
    }
    let upstream = if outbound == "direct" {
        1
    } else {
        let p = free().await;
        start(
            if outbound == "socks" {
                "socks"
            } else {
                "vless"
            },
            "direct",
            p,
            1,
        );
        p
    };
    let port = free().await;
    start(inbound, outbound, port, upstream);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let result = if udp {
        tokio::time::timeout(Duration::from_secs(4), check_udp(inbound, port, target)).await
    } else {
        tokio::time::timeout(Duration::from_secs(4), check_tcp(inbound, port, target)).await
    };
    if result.is_err() {
        panic!("{inbound}->{outbound} udp={udp} timed out");
    }
}

fn start(inbound: &str, outbound: &str, port: u16, upstream: u16) {
    let text = config(inbound, outbound, port, upstream);
    let path = std::env::temp_dir().join(format!("sv-{inbound}-{outbound}-{port}.yaml"));
    std::fs::write(&path, &text).unwrap();
    let log = std::fs::File::create(path.with_extension("log")).unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_socks-vless"))
        .arg("--child")
        .arg(&path)
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(20));
        let _ = child.kill();
        let _ = child.wait();
    });
    for _ in 0..100 {
        if std::net::TcpStream::connect_timeout(
            &format!("127.0.0.1:{port}").parse().unwrap(),
            std::time::Duration::from_millis(20),
        )
        .is_ok()
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!(
        "{}",
        std::fs::read_to_string(path.with_extension("log")).unwrap_or_default()
    );
}
async fn child() {
    println!("CHILD_START {:?}", std::env::args().collect::<Vec<_>>());
    let path = std::env::args().nth(2).unwrap();
    println!("CHILD_PATH {path}");
    tracing_subscriber::fmt()
        .with_env_filter("debug")
        .with_target(false)
        .init();
    println!("CHILD_TRACING");
    let text = std::fs::read_to_string(&path).unwrap();
    println!("CHILD_CONFIG_BYTES {}", text.len());
    let parsed = std::panic::catch_unwind(|| Config::parse(&text));
    println!("CHILD_PARSED {}", parsed.is_ok());
    let config = Config::parse(&text).expect("config");
    println!("CHILD_SERVING");
    println!(
        "SERVE_RESULT {:?}",
        socks_vless::serve(config)
            .await
            .err()
            .map(|e| e.to_string())
    );
}

async fn check_tcp(inbound: &str, port: u16, target: u16) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    if inbound == "socks" {
        socks5::client_connect(
            &mut stream,
            &Destination {
                host: "127.0.0.1".into(),
                port: target,
            },
            "",
            "",
        )
        .await
        .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut b = [0u8; 4];
        stream.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"ping");
    } else {
        let mut session = vless(&mut stream, target, false).await;
        session.write_record(&mut stream, b"ping").await.unwrap();
        assert_eq!(session.read_record(&mut stream).await.unwrap(), b"ping");
    }
}

async fn check_udp(inbound: &str, port: u16, target: u16) {
    if inbound == "socks" {
        let mut control = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let relay = socks5::client_udp_associate(&mut control, "", "")
            .await
            .unwrap_or_else(|e| panic!("{inbound} UDP handshake failed: {e}"));
        let relay = if relay.ip().is_unspecified() {
            SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, relay.port()))
        } else {
            relay
        };
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket
            .send_to(
                &socks5::encode_udp_packet("127.0.0.1", target, b"ping"),
                relay,
            )
            .await
            .unwrap();
        let mut b = [0u8; 64];
        let (n, _) = tokio::time::timeout(Duration::from_secs(3), socket.recv_from(&mut b))
            .await
            .unwrap_or_else(|_| panic!("{inbound} UDP reply timed out"))
            .unwrap();
        let (host, returned, payload) = socks5::decode_udp_packet(&b[..n]).unwrap();
        assert_eq!(
            (host, returned, payload),
            ("127.0.0.1".into(), target, b"ping".to_vec())
        );
    } else {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut session = vless(&mut stream, target, true).await;
        session
            .write_record(
                &mut stream,
                &vless_enc::encode_xudp_packet(b"ping").unwrap(),
            )
            .await
            .unwrap();
        let record = tokio::time::timeout(Duration::from_secs(3), session.read_record(&mut stream))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(vless_enc::decode_xudp_packet(&record).unwrap().0, b"ping");
    }
}

async fn vless(stream: &mut TcpStream, port: u16, udp: bool) -> socks_vless::vless_enc::Session {
    let client = ClientInstance::new(&vless_enc::parse_encryption(CLIENT, true).unwrap()).unwrap();
    let mut session = client.handshake(stream).await.unwrap();
    let id = vless_enc::parse_uuid(UUID).unwrap();
    let request = if udp {
        vless_enc::VlessRequest::udp(id, "127.0.0.1", port)
    } else {
        vless_enc::VlessRequest::tcp(id, "127.0.0.1", port)
    };
    session
        .write_record(stream, &request.encode())
        .await
        .unwrap();
    assert_eq!(
        session.read_record(stream).await.unwrap().first().copied(),
        Some(0)
    );
    session
}
async fn free() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
fn config(inbound: &str, outbound: &str, port: u16, upstream: u16) -> String {
    let i = if inbound == "socks" {
        format!("- {{protocol: socks, tag: in, listen: 127.0.0.1, port: {port}, authentication: {{method: none}}, udp: true, outbound: out}}")
    } else {
        format!("- {{protocol: vless-enc, tag: in, listen: 127.0.0.1, port: {port}, uuid: {UUID}, decryption: \"{SERVER}\", network: tcp, outbound: out}}")
    };
    let o = match outbound { "direct"=>"- {protocol: direct, tag: out}".into(), "socks"=>format!("- {{protocol: socks, tag: out, address: 127.0.0.1, port: {upstream}, udp: true}}"), _=>format!("- {{protocol: vless-enc, tag: out, address: 127.0.0.1, port: {upstream}, uuid: {UUID}, encryption: \"{CLIENT}\", network: tcp}}") };
    format!("log: {{level: debug}}\nruntime: {{worker_threads: 1}}\ndns: {{doh: https://dns.google/dns-query, bootstrap: [8.8.8.8], timeout_ms: 1000, retries: 1, cache_ttl_seconds: 1}}\ninbounds:\n{i}\noutbounds:\n{o}\nrouting: {{rules: []}}\n")
}
