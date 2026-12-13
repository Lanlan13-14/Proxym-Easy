//! Concurrent UDP forwarding shared by every inbound association.
//!
//! One association owns one local socket. Each distinct `(client, target)` pair
//! owns one upstream and one task that both sends and receives on it, so no
//! lock is ever held across an `await` and no cipher is shared between tasks.
//! Dialing happens inside the pair's own task, so a silent or slow target never
//! blocks another pair or the association loop.
//!
//! An upstream is retained until its pair is idle for [`IDLE`], so a reply always
//! leaves through the upstream the request used, and the client always receives
//! it from the association address it was told to use.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::{net::UdpSocket, sync::mpsc, task::JoinSet};

/// Datagrams queued for one pair.
pub(crate) const QUEUE: usize = 64;
/// Distinct `(client, target)` pairs per association.
pub(crate) const MAX_SESSIONS: usize = 1024;
/// A pair with no traffic in either direction for this long is dropped.
pub(crate) const IDLE: Duration = Duration::from_secs(60);

/// Upper bound on bytes a VLESS XUDP stream may buffer while waiting for the
/// rest of one frame. A whole frame is always consumed before more is read, so
/// this only ever holds partial frames: two maximum-size frames is generous.
pub(crate) const MAX_REASSEMBLY: usize = 2 * (512 + 8192 + 4);

/// State of one VLESS command-2 upstream.
pub(crate) struct VlessUplink {
    pub stream: crate::VlessTransport,
    pub reader: crate::vless_enc::SessionReader,
    pub writer: crate::vless_enc::SessionWriter,
    /// Bytes read from the stream so far that do not yet form a whole XUDP
    /// packet. A record is a plain byte stream, so it can hold several packets
    /// and a single packet may straddle two records.
    pub pending: Vec<u8>,
    /// Packets already decoded from the pending byte stream. Keeping these
    /// here prevents dropping later datagrams from the same encrypted record.
    pub decoded: std::collections::VecDeque<crate::vless_enc::XudpPacket>,
}

/// One datagram returned by an upstream, still carrying its own source.
pub(crate) struct Reply {
    pub client: SocketAddr,
    pub host: String,
    pub port: u16,
    pub payload: Vec<u8>,
}

/// Returns the next decoded VLESS XUDP packet, retaining any complete packets
/// that follow it and any incomplete trailing frame. This is separate from the
/// socket so coalescing and fragmentation can be tested without network I/O.
fn next_xudp_packet(
    pending: &mut Vec<u8>,
    decoded: &mut std::collections::VecDeque<crate::vless_enc::XudpPacket>,
) -> Result<Option<crate::vless_enc::XudpPacket>, String> {
    if let Some(packet) = decoded.pop_front() {
        return Ok(Some(packet));
    }
    if pending.is_empty() {
        return Ok(None);
    }
    match crate::vless_enc::try_decode_xudp_packets(pending) {
        Ok(Some((packets, consumed))) => {
            pending.drain(..consumed);
            decoded.extend(packets);
            Ok(decoded.pop_front())
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// How one pair reaches its target. Owned by that pair's task.
pub(crate) enum Uplink {
    /// A UDP socket already connected to the target.
    Direct(Arc<UdpSocket>),
    /// A SOCKS5 UDP relay: packets go to `relay`, not to the target. The
    /// association's control connection is kept as `_control` for as long as
    /// the relay is used, because the relay tears the association down (RFC
    /// 1928) the moment that TCP stream closes.
    Socks {
        relay: SocketAddr,
        local: Arc<UdpSocket>,
        _control: tokio::net::TcpStream,
    },
    /// A Shadowsocks server. The cipher belongs to this pair alone, so its
    /// session id and packet counters are never reset while the pair lives.
    Shadowsocks {
        server: SocketAddr,
        local: Arc<UdpSocket>,
        cipher: crate::shadowsocks::UdpCipher,
        salt_len: usize,
    },
    /// One UDP child of a shared Mux carrier. The carrier owns the wire, so
    /// `New`/`Keep`/`End` framing and the per-datagram destination are handled
    /// there and never duplicated here.
    Mux(crate::vless_mux_runtime::MuxStream),
    /// One Hysteria2 UDP association. Each pair opens its own association, so
    /// a reply for one target is never consumed by another pair.
    Hysteria2(crate::hysteria2::UdpAssociation),
    /// One VLESS command-2 stream. The target is fixed by the request header,
    /// so each pair opens its own session. The AEAD session is pre-split: the
    /// reader half owns the peer key and the writer half owns the local key, so
    /// the pair's `select!` may write a datagram and read a reply without ever
    /// sharing mutable cipher state between the two directions. It is boxed so
    /// the enum stays small next to the plain-socket variants.
    Vless(Box<VlessUplink>),
}

impl Uplink {
    async fn send(&mut self, host: &str, port: u16, datagram: &[u8]) -> Result<(), String> {
        match self {
            Self::Direct(socket) => socket
                .send(datagram)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Self::Socks { relay, local, .. } => local
                .send_to(
                    &crate::socks5::encode_udp_packet(host, port, datagram),
                    *relay,
                )
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Self::Shadowsocks {
                server,
                local,
                cipher,
                salt_len,
            } => {
                let mut salt = vec![0u8; *salt_len];
                let mut nonce = [0u8; 24];
                use rand::RngCore;
                rand::thread_rng().fill_bytes(&mut salt);
                rand::thread_rng().fill_bytes(&mut nonce);
                let packet =
                    cipher.encrypt_request(now_secs(), host, port, &[], datagram, &salt, &nonce)?;
                local
                    .send_to(&packet, *server)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            Self::Mux(stream) => stream
                .send_to(host, port, datagram)
                .await
                .map_err(|e| e.to_string()),
            Self::Hysteria2(association) => association
                .send_to(host, port, datagram)
                .await
                .map_err(|e| e.to_string()),
            Self::Vless(uplink) => {
                let record = crate::vless_enc::encode_xudp_packet_to(host, port, datagram)
                    .map_err(|e| e.to_string())?;
                uplink
                    .writer
                    .write_record(&mut uplink.stream, &record)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    /// Receives one datagram and the source it came from.
    async fn recv_from(
        &mut self,
        buffer: &mut [u8],
    ) -> Result<Option<(Vec<u8>, String, u16)>, String> {
        match self {
            Self::Direct(socket) => {
                let size = socket.recv(buffer).await.map_err(|e| e.to_string())?;
                Ok(Some((buffer[..size].to_vec(), String::new(), 0)))
            }
            Self::Socks { local, relay, .. } => {
                let (size, from) = local.recv_from(buffer).await.map_err(|e| e.to_string())?;
                // Only the relay we were told to use may answer us.
                if from != *relay {
                    return Ok(None);
                }
                let (host, port, payload) =
                    crate::socks5::decode_udp_packet(&buffer[..size]).map_err(|e| e.to_string())?;
                Ok(Some((payload, host, port)))
            }
            Self::Shadowsocks { local, cipher, .. } => {
                let (size, _) = local.recv_from(buffer).await.map_err(|e| e.to_string())?;
                let message = cipher
                    .decrypt(&buffer[..size], false, now_secs())
                    .map_err(|e| e.to_string())?;
                Ok(Some((
                    message.payload,
                    message.target.host,
                    message.target.port,
                )))
            }
            Self::Mux(stream) => stream.recv_from().await.map_err(|e| e.to_string()),
            Self::Hysteria2(association) => {
                let datagram = association.recv().await.map_err(|e| e.to_string())?;
                let (host, port) = crate::hysteria2::split_host_port(&datagram.address)
                    .map_err(|e| e.to_string())?;
                Ok(Some((datagram.data, host, port)))
            }
            Self::Vless(uplink) => {
                // A VLESS encrypted record is not an XUDP packet boundary.
                loop {
                    if let Some(packet) =
                        next_xudp_packet(&mut uplink.pending, &mut uplink.decoded)?
                    {
                        return Ok(Some((packet.payload, packet.address, packet.port)));
                    }
                    let record = uplink
                        .reader
                        .read_record(&mut uplink.stream)
                        .await
                        .map_err(|e| e.to_string())?;
                    if record.is_empty() {
                        continue;
                    }
                    uplink.pending.extend_from_slice(&record);
                    // A peer cannot make this buffer grow without bound: a
                    // whole frame is always consumed above, so only the bytes
                    // of one partial frame can remain.
                    if uplink.pending.len() > MAX_REASSEMBLY {
                        return Err("VLESS XUDP stream exceeded its reassembly limit".into());
                    }
                }
            }
        }
    }
}

/// Every pair of one association, plus the task set that drives them.
pub(crate) struct Pairs {
    queues: HashMap<(SocketAddr, String, u16), mpsc::Sender<Vec<u8>>>,
    last: HashMap<(SocketAddr, String, u16), tokio::time::Instant>,
    replies: mpsc::Sender<Reply>,
    tasks: JoinSet<()>,
    closed: mpsc::UnboundedSender<(SocketAddr, String, u16)>,
    closed_rx: mpsc::UnboundedReceiver<(SocketAddr, String, u16)>,
    /// Pairs that moved a datagram in either direction. A busy pair is never
    /// idle-swept just because the client is only receiving.
    touched: mpsc::Sender<(SocketAddr, String, u16)>,
    touched_rx: mpsc::Receiver<(SocketAddr, String, u16)>,
}

impl Pairs {
    pub(crate) fn new() -> (Self, mpsc::Receiver<Reply>) {
        let (tx, rx) = mpsc::channel(QUEUE);
        let (closed_tx, closed_rx) = mpsc::unbounded_channel();
        let (touched, touched_rx) = mpsc::channel(QUEUE);
        (
            Self {
                queues: HashMap::new(),
                last: HashMap::new(),
                replies: tx,
                tasks: JoinSet::new(),
                closed: closed_tx,
                closed_rx,
                touched,
                touched_rx,
            },
            rx,
        )
    }

    pub(crate) fn len(&self) -> usize {
        self.queues.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queues.is_empty()
    }

    /// Every live `(client, host, port)` key.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &(SocketAddr, String, u16)> {
        self.queues.keys()
    }

    /// Queues a datagram on an existing pair. Returns `false` when the pair
    /// does not exist yet and the caller must dial it.
    ///
    /// A full queue drops only this datagram: a slow target applies
    /// backpressure instead of growing memory without limit.
    pub(crate) fn send(
        &mut self,
        client: SocketAddr,
        host: &str,
        port: u16,
        payload: &[u8],
    ) -> bool {
        let key = (client, host.to_owned(), port);
        let Some(queue) = self.queues.get(&key) else {
            return false;
        };
        if queue.try_send(payload.to_vec()).is_err() {
            return false;
        }
        self.last.insert(key, tokio::time::Instant::now());
        true
    }

    /// Starts a pair. `dial` runs inside the new task, so this never blocks.
    /// The first datagram is queued before the upstream exists.
    pub(crate) fn open<F, Fut>(
        &mut self,
        client: SocketAddr,
        host: String,
        port: u16,
        first: Vec<u8>,
        dial: F,
    ) where
        F: FnOnce(String, u16) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Uplink, String>> + Send + 'static,
    {
        if self.queues.len() >= MAX_SESSIONS {
            tracing::debug!("UDP session limit reached; dropping datagram");
            return;
        }
        let key = (client, host.clone(), port);
        if self.queues.contains_key(&key) {
            return;
        }
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE);
        let replies = self.replies.clone();
        let closed = self.closed.clone();
        let task_key = key.clone();
        let touched = self.touched.clone();
        let touch_key = key.clone();
        let dial_host = host.clone();
        self.tasks.spawn(async move {
            let mut uplink = match dial(dial_host, port).await {
                Ok(uplink) => uplink,
                Err(error) => {
                    tracing::debug!(%error, "UDP upstream dial failed");
                    let _ = closed.send(task_key.clone());
                    return;
                }
            };
            let mut buffer = vec![0u8; 65_535];
            let mut first = Some(first);
            // One mutable borrow at a time: the queued first datagram is written
            // before the pair waits for the next datagram or one reply. A reply
            // is never consumed by a different pair because each pair owns its
            // upstream socket.
            let mut alive = true;
            if let Some(datagram) = first.take() {
                if uplink.send(&host, port, &datagram).await.is_err() {
                    alive = false;
                }
            }
            while alive {
                tokio::select! {
                    datagram = rx.recv() => {
                        let Some(datagram) = datagram else { break };
                        if uplink.send(&host, port, &datagram).await.is_err() {
                            break;
                        }
                    }
                    received = uplink.recv_from(&mut buffer) => match received {
                        Ok(Some((payload, from_host, from_port))) => {
                            // A reply proves the pair is alive even when the
                            // client sends nothing, so refresh its idleness.
                            let _ = touched.try_send(touch_key.clone());
                            if replies
                                .send(Reply {
                                    client,
                                    host: if from_host.is_empty() { host.clone() } else { from_host },
                                    port: if from_port == 0 { port } else { from_port },
                                    payload,
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::debug!(%error, "UDP upstream receive failed");
                            break;
                        }
                    },
                }
            }
            let _ = closed.send(task_key.clone());
            // Drain so the association's `try_send` never waits on a dead pair.
            while rx.recv().await.is_some() {}
        });
        self.queues.insert(key.clone(), tx);
        self.last.insert(key, tokio::time::Instant::now());
    }

    /// Removes finished and idle pairs and reaps their tasks.
    pub(crate) fn sweep(&mut self) {
        self.sweep_after(IDLE);
    }

    /// `sweep` with an explicit idle timeout, so tests need no paused clock.
    pub(crate) fn sweep_after(&mut self, idle: Duration) {
        while let Ok(key) = self.touched_rx.try_recv() {
            self.last.insert(key, tokio::time::Instant::now());
        }
        while let Ok(key) = self.closed_rx.try_recv() {
            self.queues.remove(&key);
            self.last.remove(&key);
        }
        let idle: Vec<_> = self
            .last
            .iter()
            .filter(|(_, instant)| instant.elapsed() >= idle)
            .map(|(key, _)| key.clone())
            .collect();
        for key in idle {
            self.queues.remove(&key);
            self.last.remove(&key);
        }
        while self.tasks.try_join_next().is_some() {}
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or(0)
}

/// Binds the association socket on the same local address as the control
/// channel, so a client behind the same interface can reach it.
pub(crate) async fn association_socket(
    control: &tokio::net::TcpStream,
) -> Result<UdpSocket, Box<dyn std::error::Error + Send + Sync>> {
    Ok(UdpSocket::bind((control.local_addr()?.ip(), 0)).await?)
}

/// Wraps one reply as a SOCKS5 UDP packet.
pub(crate) fn socks_reply(reply: &Reply) -> Vec<u8> {
    crate::socks5::encode_udp_packet(&reply.host, reply.port, &reply.payload)
}

/// One association's idle sweep interval.
pub(crate) fn sweep_interval() -> tokio::time::Interval {
    tokio::time::interval(Duration::from_secs(15))
}

/// Waits for one upstream reply, or for the next sweep tick (`None`).
pub(crate) async fn next_event(
    replies: &mut mpsc::Receiver<Reply>,
    sweep: &mut tokio::time::Interval,
) -> Option<Reply> {
    tokio::select! {
        reply = replies.recv() => reply,
        _ = sweep.tick() => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The association socket is the only address a reply may come from.
    #[tokio::test]
    async fn association_socket_shares_the_control_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let socket = association_socket(&control).await.unwrap();
        assert_eq!(
            socket.local_addr().unwrap().ip(),
            control.local_addr().unwrap().ip()
        );
        assert_ne!(socket.local_addr().unwrap().port(), 0);
    }

    /// A SOCKS reply is encoded with the datagram's own source, not the
    /// association address.
    #[test]
    fn socks_reply_carries_the_datagram_source() {
        let reply = Reply {
            client: "127.0.0.1:40000".parse().unwrap(),
            host: "203.0.113.10".into(),
            port: 53,
            payload: b"answer".to_vec(),
        };
        let packet = socks_reply(&reply);
        let (host, port, payload) = crate::socks5::decode_udp_packet(&packet).unwrap();
        assert_eq!(
            (host.as_str(), port, payload),
            ("203.0.113.10", 53, b"answer".to_vec())
        );
    }

    /// A slow upstream applies backpressure instead of growing without bound.
    #[tokio::test]
    async fn a_full_pair_queue_drops_instead_of_growing() {
        let (mut pairs, _replies) = Pairs::new();
        let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = target.local_addr().unwrap().port();
        let client: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        pairs.open(
            client,
            "127.0.0.1".into(),
            port,
            vec![0u8; 8],
            |host, port| async move {
                let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                socket
                    .connect((host.as_str(), port))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(Uplink::Direct(Arc::new(socket)))
            },
        );
        // Fill the queue well past its bound; nothing may block or grow.
        for _ in 0..QUEUE * 4 {
            let _ = pairs.send(client, "127.0.0.1", port, &[0u8; 8]);
        }
        assert!(pairs.len() == 1);
        pairs.sweep();
    }

    /// Coalesced XUDP frames are returned one at a time without losing later datagrams.
    #[test]
    fn xudp_buffer_keeps_coalesced_datagrams() {
        let first = crate::vless_enc::encode_xudp_packet_to("1.1.1.1", 53, b"one").unwrap();
        let second = crate::vless_enc::encode_xudp_packet_to("1.0.0.1", 123, b"two").unwrap();
        let mut pending = [first, second].concat();
        let mut decoded = std::collections::VecDeque::new();
        let a = next_xudp_packet(&mut pending, &mut decoded)
            .unwrap()
            .unwrap();
        let b = next_xudp_packet(&mut pending, &mut decoded)
            .unwrap()
            .unwrap();
        assert_eq!(
            (a.address.as_str(), a.port, a.payload.as_slice()),
            ("1.1.1.1", 53, b"one".as_slice())
        );
        assert_eq!(
            (b.address.as_str(), b.port, b.payload.as_slice()),
            ("1.0.0.1", 123, b"two".as_slice())
        );
        assert!(next_xudp_packet(&mut pending, &mut decoded)
            .unwrap()
            .is_none());
    }

    /// An incomplete trailing XUDP frame remains buffered after complete frames.
    #[test]
    fn xudp_buffer_preserves_fragmented_trailing_frame() {
        let first = crate::vless_enc::encode_xudp_packet_to("1.1.1.1", 53, b"one").unwrap();
        let second = crate::vless_enc::encode_xudp_packet_to("1.0.0.1", 123, b"second").unwrap();
        let split = second.len() - 2;
        let mut pending = [first, second[..split].to_vec()].concat();
        let mut decoded = std::collections::VecDeque::new();
        let packet = next_xudp_packet(&mut pending, &mut decoded)
            .unwrap()
            .unwrap();
        assert_eq!(packet.payload, b"one");
        assert_eq!(next_xudp_packet(&mut pending, &mut decoded).unwrap(), None);
        pending.extend_from_slice(&second[split..]);
        assert_eq!(
            next_xudp_packet(&mut pending, &mut decoded)
                .unwrap()
                .unwrap()
                .payload,
            b"second"
        );
    }

    /// Idle pairs are removed by the sweep.
    #[tokio::test]
    async fn idle_pairs_are_swept() {
        let (mut pairs, _replies) = Pairs::new();
        let client: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        pairs.open(
            client,
            "127.0.0.1".into(),
            53,
            vec![1, 2, 3],
            |_host, _port| async { Err("no upstream".to_string()) },
        );
        assert_eq!(pairs.len(), 1);
        // A zero idle timeout makes every pair due immediately.
        pairs.sweep_after(Duration::ZERO);
        assert!(pairs.is_empty());
    }
}
