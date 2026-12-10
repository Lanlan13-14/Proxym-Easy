use std::net::{IpAddr, SocketAddr};

use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Error)]
pub enum SocksError {
    #[error("SOCKS5 client closed the handshake")]
    Closed,
    #[error("unsupported SOCKS version {0}")]
    Version(u8),
    #[error("SOCKS authentication failed")]
    Authentication,
    #[error("unsupported SOCKS command {0}")]
    Command(u8),
    #[error("unsupported SOCKS address type {0}")]
    AddressType(u8),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub type SocksResult<T> = Result<T, SocksError>;

#[derive(Clone, Debug)]
pub enum SocksCredential {
    None,
    Password { username: String, password: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocksRequest {
    pub command: u8,
    pub host: String,
    pub port: u16,
}

pub const CONNECT: u8 = 1;
pub const UDP_ASSOCIATE: u8 = 3;

pub async fn client_connect(
    stream: &mut TcpStream,
    destination: &crate::router::Destination,
    username: &str,
    password: &str,
) -> SocksResult<()> {
    client_command(
        stream,
        CONNECT,
        &destination.host,
        destination.port,
        username,
        password,
    )
    .await?;
    Ok(())
}

pub async fn client_udp_associate(
    stream: &mut TcpStream,
    username: &str,
    password: &str,
) -> SocksResult<SocketAddr> {
    let bound = client_command(stream, UDP_ASSOCIATE, "0.0.0.0", 0, username, password).await?;
    Ok(bound)
}

async fn client_command(
    stream: &mut TcpStream,
    command: u8,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
) -> SocksResult<SocketAddr> {
    let method = u8::from(!username.is_empty());
    let offered = if method == 2 { vec![2] } else { vec![0] };
    let mut greeting = vec![5, offered.len() as u8];
    greeting.extend_from_slice(&offered);
    stream.write_all(&greeting).await?;
    stream.flush().await?;
    let mut selected = [0u8; 2];
    stream.read_exact(&mut selected).await.map_err(closed)?;
    if selected != [5, method] {
        return Err(SocksError::Authentication);
    }
    if method == 2 {
        stream.write_all(&[1, username.len() as u8]).await?;
        stream.write_all(username.as_bytes()).await?;
        stream.write_all(&[password.len() as u8]).await?;
        stream.write_all(password.as_bytes()).await?;
        let mut auth = [0u8; 2];
        stream.read_exact(&mut auth).await.map_err(closed)?;
        if auth != [1, 0] {
            return Err(SocksError::Authentication);
        }
    }
    let mut request = vec![5, command, 0];
    encode_address(&mut request, host, port);
    stream.write_all(&request).await?;
    stream.flush().await?;
    let mut response = [0u8; 4];
    stream.read_exact(&mut response).await.map_err(closed)?;
    if response[0] != 5 {
        return Err(SocksError::Version(response[0]));
    }
    if response[1] != 0 {
        return Err(SocksError::Command(response[1]));
    }
    let (host, port) = read_address(stream, response[3]).await?;
    format!("{host}:{port}")
        .parse()
        .map_err(|_| SocksError::AddressType(response[3]))
}

fn encode_address(out: &mut Vec<u8>, host: &str, port: u16) {
    if let Ok(IpAddr::V4(ip)) = host.parse() {
        out.push(1);
        out.extend_from_slice(&ip.octets());
    } else if let Ok(IpAddr::V6(ip)) = host.parse() {
        out.push(4);
        out.extend_from_slice(&ip.octets());
    } else {
        out.push(3);
        out.push(host.len() as u8);
        out.extend_from_slice(host.as_bytes());
    }
    out.extend_from_slice(&port.to_be_bytes());
}

pub async fn accept(
    stream: &mut TcpStream,
    credential: &SocksCredential,
) -> SocksResult<SocksRequest> {
    let mut methods = [0u8; 2];
    stream.read_exact(&mut methods).await.map_err(closed)?;
    if methods[0] != 5 {
        return Err(SocksError::Version(methods[0]));
    }
    let mut offered = vec![0u8; usize::from(methods[1])];
    stream.read_exact(&mut offered).await.map_err(closed)?;
    let required = match credential {
        SocksCredential::None => 0,
        SocksCredential::Password { .. } => 2,
    };
    if !offered.contains(&required) {
        stream.write_all(&[5, 0xff]).await?;
        return Err(SocksError::Authentication);
    }
    stream.write_all(&[5, required]).await?;
    stream.flush().await?;
    if required == 2 {
        authenticate(stream, credential).await?;
    }

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await.map_err(closed)?;
    if head[0] != 5 {
        return Err(SocksError::Version(head[0]));
    }
    if head[1] != CONNECT && head[1] != UDP_ASSOCIATE {
        reply(stream, 7, &SocketAddr::from(([0, 0, 0, 0], 0))).await?;
        return Err(SocksError::Command(head[1]));
    }
    let (host, port) = read_address(stream, head[3]).await?;
    Ok(SocksRequest {
        command: head[1],
        host,
        port,
    })
}

pub async fn reply_success(stream: &mut TcpStream, bound: SocketAddr) -> SocksResult<()> {
    reply(stream, 0, &bound).await
}

pub async fn reply_failure(stream: &mut TcpStream) -> SocksResult<()> {
    reply(stream, 5, &SocketAddr::from(([0, 0, 0, 0], 0))).await
}

async fn authenticate(stream: &mut TcpStream, credential: &SocksCredential) -> SocksResult<()> {
    let SocksCredential::Password { username, password } = credential else {
        return Ok(());
    };
    let version = stream.read_u8().await.map_err(closed)?;
    if version != 1 {
        return Err(SocksError::Authentication);
    }
    let user_len = usize::from(stream.read_u8().await.map_err(closed)?);
    let mut user = vec![0u8; user_len];
    stream.read_exact(&mut user).await.map_err(closed)?;
    let pass_len = usize::from(stream.read_u8().await.map_err(closed)?);
    let mut pass = vec![0u8; pass_len];
    stream.read_exact(&mut pass).await.map_err(closed)?;
    let ok = user == username.as_bytes() && pass == password.as_bytes();
    stream.write_all(&[1, if ok { 0 } else { 1 }]).await?;
    stream.flush().await?;
    if ok {
        Ok(())
    } else {
        Err(SocksError::Authentication)
    }
}

async fn read_address(stream: &mut TcpStream, kind: u8) -> SocksResult<(String, u16)> {
    let host = match kind {
        1 => {
            let mut bytes = [0u8; 4];
            stream.read_exact(&mut bytes).await?;
            IpAddr::from(bytes).to_string()
        }
        3 => {
            let len = usize::from(stream.read_u8().await?);
            let mut bytes = vec![0u8; len];
            stream.read_exact(&mut bytes).await?;
            String::from_utf8(bytes).map_err(|_| SocksError::AddressType(kind))?
        }
        4 => {
            let mut bytes = [0u8; 16];
            stream.read_exact(&mut bytes).await?;
            IpAddr::from(bytes).to_string()
        }
        other => {
            reply(stream, 8, &SocketAddr::from(([0, 0, 0, 0], 0))).await?;
            return Err(SocksError::AddressType(other));
        }
    };
    let port = stream.read_u16().await?;
    Ok((host, port))
}

async fn reply(stream: &mut TcpStream, status: u8, bound: &SocketAddr) -> SocksResult<()> {
    let mut out = vec![5, status, 0];
    match bound.ip() {
        IpAddr::V4(ip) => {
            out.push(1);
            out.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            out.push(4);
            out.extend_from_slice(&ip.octets());
        }
    }
    out.extend_from_slice(&bound.port().to_be_bytes());
    stream.write_all(&out).await?;
    Ok(())
}

fn closed(error: std::io::Error) -> SocksError {
    if error.kind() == std::io::ErrorKind::UnexpectedEof {
        SocksError::Closed
    } else {
        SocksError::Io(error)
    }
}

pub fn encode_udp_packet(host: &str, port: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0];
    if let Ok(IpAddr::V4(ip)) = host.parse() {
        out.push(1);
        out.extend_from_slice(&ip.octets());
    } else if let Ok(IpAddr::V6(ip)) = host.parse() {
        out.push(4);
        out.extend_from_slice(&ip.octets());
    } else {
        out.push(3);
        out.push(host.len() as u8);
        out.extend_from_slice(host.as_bytes());
    }
    out.extend_from_slice(&port.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode_udp_packet(packet: &[u8]) -> SocksResult<(String, u16, Vec<u8>)> {
    if packet.len() < 10 || packet[2] != 0 {
        return Err(SocksError::AddressType(0));
    }
    let (host, next) = match packet[3] {
        1 => (
            IpAddr::from(<[u8; 4]>::try_from(&packet[4..8]).unwrap()).to_string(),
            8,
        ),
        4 => (
            IpAddr::from(<[u8; 16]>::try_from(&packet[4..20]).unwrap()).to_string(),
            20,
        ),
        3 => {
            let len = usize::from(packet[4]);
            let end = 5 + len;
            (
                String::from_utf8(packet[5..end].to_vec())
                    .map_err(|_| SocksError::AddressType(3))?,
                end,
            )
        }
        other => return Err(SocksError::AddressType(other)),
    };
    if packet.len() < next + 2 {
        return Err(SocksError::AddressType(0));
    }
    let port = u16::from_be_bytes([packet[next], packet[next + 1]]);
    Ok((host, port, packet[next + 2..].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn password_connect_round_trip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = accept(
                &mut stream,
                &SocksCredential::Password {
                    username: "u".into(),
                    password: "p".into(),
                },
            )
            .await
            .unwrap();
            let bound = stream.local_addr().unwrap();
            reply_success(&mut stream, bound).await.unwrap();
            request
        });
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(&[5, 1, 2, 1, 1, b'u', 1, b'p', 5, 1, 0, 1, 1, 2, 3, 4, 0, 80])
            .await
            .unwrap();
        let mut response = [0u8; 2];
        client.read_exact(&mut response).await.unwrap();
        assert_eq!(response, [5, 2]);
        let mut auth = [0u8; 2];
        client.read_exact(&mut auth).await.unwrap();
        assert_eq!(auth, [1, 0]);
        let request = server.await.unwrap();
        assert_eq!(request.host, "1.2.3.4");
        assert_eq!(request.port, 80);
    }
}
