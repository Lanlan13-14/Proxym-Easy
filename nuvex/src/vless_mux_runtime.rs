//! Xray Mux carrier runtime: one command-3 (`v1.mux.cool`) connection per
//! outbound tag carries many child streams.
//!
//! Both sides run the same shape: one dedicated record reader task, one
//! dedicated writer, and bounded per-child queues. A child that is dropped
//! sends exactly one `End` frame. Child ids are monotonic per carrier and are
//! never reused, so a late frame for a retired id is ignored instead of being
//! delivered to a new stream.
//!
//! UDP over Mux follows `FrameMetadata.WriteTo`: a `New` frame carries the
//! target and (when it has data) the 8-byte XUDP `GlobalID`; every data frame
//! repeats its own destination, so one child session can carry datagrams for
//! several targets.
use crate::vless_enc::{Session, SessionWriter};
use crate::vless_mux::{self as frame, MuxFrame};
use crate::{
    dns::DnsClient,
    router::{Destination, Router},
    RemoteLink, VlessTransport,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
type Error = Box<dyn std::error::Error + Send + Sync>;
const QUEUE: usize = 32;
const CHILDREN: usize = 1024;
const IDLE: Duration = Duration::from_secs(60);

/// One datagram received on a UDP child: payload plus its own source address.
pub(crate) type UdpPacket = (Vec<u8>, String, u16);

pub(crate) struct MuxStream {
    id: u16,
    carrier: Arc<Carrier>,
    incoming: mpsc::Receiver<Result<UdpPacket, String>>,
}
impl MuxStream {
    /// Sends one datagram. Each datagram becomes exactly one frame that keeps
    /// its own destination; it is never split like a TCP stream.
    pub(crate) async fn send_to(&self, host: &str, port: u16, bytes: &[u8]) -> Result<(), Error> {
        self.carrier
            .commands
            .send(Command::Packet(
                self.id,
                host.to_owned(),
                port,
                bytes.to_vec(),
            ))
            .await
            .map_err(|_| "mux carrier closed")?;
        Ok(())
    }
    pub(crate) async fn recv_from(&mut self) -> Result<Option<UdpPacket>, Error> {
        match self.incoming.recv().await {
            Some(Ok((bytes, host, port))) => Ok(Some((bytes, host, port))),
            Some(Err(error)) => Err(error.into()),
            None => Ok(None),
        }
    }
    pub(crate) async fn write(&self, data: &[u8]) -> Result<(), Error> {
        for chunk in data.chunks(frame::MAX_PAYLOAD) {
            self.carrier
                .commands
                .send(Command::Data(self.id, chunk.to_vec()))
                .await
                .map_err(|_| "mux carrier closed")?;
        }
        Ok(())
    }
    pub(crate) async fn read(&mut self) -> Result<Option<Vec<u8>>, Error> {
        match self.incoming.recv().await {
            Some(Ok((bytes, _, _))) => Ok(Some(bytes)),
            Some(Err(error)) => Err(error.into()),
            None => Ok(None),
        }
    }
}
impl Drop for MuxStream {
    fn drop(&mut self) {
        // Closing is best effort: a dead carrier has already closed every child.
        let _ = self.carrier.closes.send(self.id);
    }
}
pub(crate) struct Carrier {
    commands: mpsc::Sender<Command>,
    // A stream sends exactly one close on drop. No payload uses this channel.
    closes: mpsc::UnboundedSender<u16>,
}
enum Command {
    Open(
        Destination,
        bool,
        oneshot::Sender<Result<(u16, mpsc::Receiver<Result<UdpPacket, String>>), String>>,
    ),
    Data(u16, Vec<u8>),
    Packet(u16, String, u16, Vec<u8>),
}

/// Opens a child on the carrier for `outbound.tag`, creating the carrier once.
///
/// Only carrier creation is serialized, and only through the per-tag
/// `mux_init` lock: a handshake for one outbound never blocks another tag, and
/// the pool lock is never held across network I/O.
pub(crate) async fn connect(
    outbound: &crate::config::VlessEncOutbound,
    destination: &Destination,
    dns: &DnsClient,
    udp: bool,
) -> Result<RemoteLink, Error> {
    let carrier = match live_carrier(dns, &outbound.tag).await {
        Some(carrier) => carrier,
        None => {
            let init = dns
                .mux_init
                .lock()
                .await
                .entry(outbound.tag.clone())
                .or_default()
                .clone();
            let _guard = init.lock().await;
            // Another task may have finished the handshake while we waited.
            match live_carrier(dns, &outbound.tag).await {
                Some(carrier) => carrier,
                None => {
                    let carrier = open_carrier(outbound, dns).await?;
                    dns.mux_pool
                        .lock()
                        .await
                        .insert(outbound.tag.clone(), carrier.clone());
                    carrier
                }
            }
        }
    };
    let (tx, rx) = oneshot::channel();
    carrier
        .commands
        .send(Command::Open(destination.clone(), udp, tx))
        .await
        .map_err(|_| "mux carrier closed")?;
    let (id, incoming) = rx.await.map_err(|_| "mux carrier closed")??;
    Ok(RemoteLink::Mux(MuxStream {
        id,
        carrier,
        incoming,
    }))
}

async fn live_carrier(dns: &DnsClient, tag: &str) -> Option<Arc<Carrier>> {
    dns.mux_pool
        .lock()
        .await
        .get(tag)
        .filter(|carrier| !carrier.commands.is_closed())
        .cloned()
}

async fn open_carrier(
    outbound: &crate::config::VlessEncOutbound,
    dns: &DnsClient,
) -> Result<Arc<Carrier>, Error> {
    let (mut stream, mut session) = crate::connect_vless_session(outbound, dns).await?;
    let uuid = crate::vless_enc::parse_uuid(&outbound.uuid)?;
    let request = crate::vless_enc::VlessRequest {
        uuid,
        command: frame::COMMAND_MUX,
        address: frame::MUX_ADDRESS.into(),
        port: 0,
    }
    .encode();
    session.write_record(&mut stream, &request).await?;
    let response = session.read_record(&mut stream).await?;
    let consumed = crate::vless_enc::decode_response(&response)?;
    let pending = response[consumed..].to_vec();
    let (tx, rx) = mpsc::channel(QUEUE);
    let (close_tx, close_rx) = mpsc::unbounded_channel();
    let carrier = Arc::new(Carrier {
        commands: tx,
        closes: close_tx,
    });
    tokio::spawn(async move {
        if let Err(error) = drive_client(stream, session, pending, rx, close_rx).await {
            tracing::debug!(%error, "mux carrier closed");
        }
    });
    Ok(carrier)
}

async fn drive_client(
    stream: VlessTransport,
    session: Session,
    mut pending: Vec<u8>,
    mut commands: mpsc::Receiver<Command>,
    mut closes: mpsc::UnboundedReceiver<u16>,
) -> Result<(), Error> {
    let (mut input, mut output) = tokio::io::split(stream);
    let (mut reader, mut writer) = session.into_split();
    let (record_tx, mut records) = mpsc::channel(QUEUE);
    // The reader task is the only owner of the record reader, so a cancelled
    // frame never loses half a record. It ends when the socket closes or the
    // carrier stops consuming records, and it is aborted when this carrier
    // exits so no task is left waiting on a dead socket.
    let reader_task = tokio::spawn(async move {
        loop {
            match reader.read_record(&mut input).await {
                Ok(bytes) => {
                    if record_tx.send(bytes).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let mut children: HashMap<u16, mpsc::Sender<Result<UdpPacket, String>>> = HashMap::new();
    let mut next_id = 1u32;
    let result = drive_loop(
        &mut pending,
        &mut records,
        &mut commands,
        &mut closes,
        &mut writer,
        &mut output,
        &mut children,
        &mut next_id,
    )
    .await;
    // Always stop the reader, whether the loop ended normally or failed.
    reader_task.abort();
    result
}

#[allow(clippy::too_many_arguments)]
async fn drive_loop<W: AsyncWrite + Unpin>(
    pending: &mut Vec<u8>,
    records: &mut mpsc::Receiver<Vec<u8>>,
    commands: &mut mpsc::Receiver<Command>,
    closes: &mut mpsc::UnboundedReceiver<u16>,
    writer: &mut SessionWriter,
    output: &mut W,
    children: &mut HashMap<u16, mpsc::Sender<Result<UdpPacket, String>>>,
    next_id: &mut u32,
) -> Result<(), Error> {
    loop {
        while let Some(received) = crate::next_mux_frame(pending).await? {
            match received.status {
                frame::STATUS_KEEP | frame::STATUS_NEW
                    if received.option & frame::OPTION_DATA != 0 =>
                {
                    let packet = match (&received.address, received.port) {
                        (Some(host), Some(port)) => (received.payload, host.clone(), port),
                        _ => (received.payload, String::new(), 0),
                    };
                    if let Some(child) = children.get_mut(&received.session_id) {
                        if child.try_send(Ok(packet)).is_err() {
                            children.remove(&received.session_id);
                            send(writer, output, MuxFrame::end(received.session_id, true)).await?;
                        }
                    }
                }
                frame::STATUS_END => {
                    if let Some(mut child) = children.remove(&received.session_id) {
                        if received.option & frame::OPTION_ERROR != 0 {
                            let _ = child.try_send(Err("mux target failed".into()));
                        }
                        // Dropping the sender closes the child's receiver.
                    }
                }
                _ => {}
            }
        }
        tokio::select! {
            record = records.recv() => match record { Some(bytes) => pending.extend(bytes), None => break },
            command = commands.recv() => match command {
                Some(Command::Open(destination, udp, reply)) => {
                    if children.len() >= CHILDREN || *next_id > u16::MAX as u32 {
                        let _ = reply.send(Err("mux carrier session limit reached".into()));
                        continue;
                    }
                    let id = *next_id as u16;
                    *next_id += 1;
                    let opened = if udp {
                        MuxFrame::open_udp(id, &destination.host, destination.port, &[], None)?
                    } else {
                        MuxFrame::open(id, &destination.host, destination.port, &[])?
                    };
                    send(writer, output, opened).await?;
                    let (tx, rx) = mpsc::channel(QUEUE);
                    children.insert(id, tx);
                    if reply.send(Ok((id, rx))).is_err() {
                        children.remove(&id);
                        send(writer, output, MuxFrame::end(id,false)).await?;
                    }
                }
                Some(Command::Data(id, bytes)) if children.contains_key(&id) => {
                    send(writer, output, MuxFrame::data(id,&bytes)?).await?;
                }
                Some(Command::Packet(id, host, port, bytes)) if children.contains_key(&id) => {
                    send(writer, output, MuxFrame::packet(id, &host, port, &bytes)?).await?;
                }
                Some(_) => {},
                None => break,
            },
            Some(id) = closes.recv() => {
                if children.remove(&id).is_some() { send(writer, output, MuxFrame::end(id,false)).await?; }
            }
            _ = tokio::time::sleep(IDLE), if children.is_empty() => break,
        }
    }
    // Every child sender is dropped here, which closes each child receiver.
    Ok(())
}

async fn send<W: AsyncWrite + Unpin>(
    writer: &mut SessionWriter,
    output: &mut W,
    frame: MuxFrame,
) -> Result<(), Error> {
    writer.write_record(output, &frame.encode()?).await?;
    output.flush().await?;
    Ok(())
}

enum ChildEvent {
    Data(u16, Vec<u8>),
    Packet(u16, Vec<u8>, String, u16),
    End(u16, bool),
}

/// Uplink payload for one child: a TCP chunk, or a datagram with its target.
enum ChildUplink {
    Data(Vec<u8>),
    Packet(Vec<u8>, String, u16),
}

/// Serves one inbound command-3 connection: every child becomes a routed
/// outbound connection. The function returns when the carrier closes; every
/// child task is then aborted or finishes on its own closed channel.
pub(crate) async fn serve<S>(
    client: S,
    session: Session,
    mut pending: Vec<u8>,
    dns: Arc<DnsClient>,
    router: Router,
    inbound: String,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut input, mut output) = tokio::io::split(client);
    let (mut reader, mut writer) = session.into_split();
    writer
        .write_record(&mut output, &crate::vless_enc::encode_response())
        .await?;
    output.flush().await?;
    let (event_tx, mut events) = mpsc::channel(QUEUE);
    let (record_tx, mut records) = mpsc::channel(QUEUE);
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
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
    // The reader task joins `tasks`, so it is aborted with every child when
    // this carrier returns.
    struct Served {
        outgoing: mpsc::Sender<ChildUplink>,
        task: tokio::task::AbortHandle,
    }
    let mut children: HashMap<u16, Served> = HashMap::new();
    loop {
        while let Some(opened) = crate::next_mux_frame(&mut pending).await? {
            let id = opened.session_id;
            match opened.status {
                frame::STATUS_NEW => {
                    if children.contains_key(&id) {
                        return Err("duplicate mux session".into());
                    }
                    if children.len() >= CHILDREN {
                        send(&mut writer, &mut output, MuxFrame::end(id, true)).await?;
                        continue;
                    }
                    let destination = Destination {
                        host: opened.address.clone().ok_or("missing mux target")?,
                        port: opened.port.ok_or("missing mux port")?,
                    };
                    let udp = opened.is_udp();
                    let outbound = router.select(&inbound, &destination).clone();
                    let dns = dns.clone();
                    let events = event_tx.clone();
                    let (tx, mut rx) = mpsc::channel::<ChildUplink>(QUEUE);
                    let initial = (!opened.payload.is_empty()).then(|| {
                        if udp {
                            ChildUplink::Packet(
                                opened.payload.clone(),
                                destination.host.clone(),
                                destination.port,
                            )
                        } else {
                            ChildUplink::Data(opened.payload.clone())
                        }
                    });
                    let task = tasks.spawn(async move {
                        let result: Result<(), Error> = async {
                            let mut remote = if udp {
                                crate::open_udp_outbound_public(&outbound, &destination, &dns)
                                    .await?
                            } else {
                                crate::open_outbound_public(&outbound, &destination, &dns)
                                    .await?
                            };
                            if let Some(first) = initial {
                                forward(&mut remote, first).await?;
                            }
                            // The idle deadline moves after every datagram or
                            // read, so an active child is never cut off.
                            let idle = tokio::time::sleep(IDLE);
                            tokio::pin!(idle);
                            loop {
                                let activity = if udp {
                                    tokio::select! {
                                        uplink = rx.recv() => {
                                            match uplink {
                                                Some(uplink) => forward(&mut remote, uplink).await?,
                                                None => break,
                                            }
                                            true
                                        }
                                        packet = remote.read_packet() => {
                                            match packet? {
                                                Some((bytes, host, port)) => {
                                                    if events.send(ChildEvent::Packet(id, bytes, host, port)).await.is_err() {
                                                        break;
                                                    }
                                                    true
                                                }
                                                None => false,
                                            }
                                        }
                                        _ = &mut idle => break,
                                    }
                                } else {
                                    tokio::select! {
                                        uplink = rx.recv() => {
                                            match uplink {
                                                Some(uplink) => forward(&mut remote, uplink).await?,
                                                None => break,
                                            }
                                            true
                                        }
                                        read = remote.read() => {
                                            match read? {
                                                Some(bytes) => {
                                                    if events.send(ChildEvent::Data(id, bytes)).await.is_err() { break }
                                                }
                                                None => break,
                                            }
                                            true
                                        }
                                        _ = &mut idle => break,
                                    }
                                };
                                if activity {
                                    idle.as_mut().reset(tokio::time::Instant::now() + IDLE);
                                }
                            }
                            Ok(())
                        }.await;
                        let _ = events.send(ChildEvent::End(id, result.is_err())).await;
                    });
                    children.insert(id, Served { outgoing: tx, task });
                }
                frame::STATUS_KEEP if opened.option & frame::OPTION_DATA != 0 => {
                    let uplink = if opened.is_udp() {
                        let (Some(host), Some(port)) = (opened.address.clone(), opened.port) else {
                            continue;
                        };
                        ChildUplink::Packet(opened.payload, host, port)
                    } else {
                        ChildUplink::Data(opened.payload)
                    };
                    if let Some(child) = children.get_mut(&id) {
                        if child.outgoing.try_send(uplink).is_err() {
                            if let Some(child) = children.remove(&id) {
                                child.task.abort();
                            }
                            send(&mut writer, &mut output, MuxFrame::end(id, true)).await?;
                        }
                    } else {
                        send(&mut writer, &mut output, MuxFrame::end(id, true)).await?;
                    }
                }
                frame::STATUS_END => {
                    if let Some(child) = children.remove(&id) {
                        child.task.abort();
                    }
                }
                _ => {}
            }
        }
        tokio::select! {
            record = records.recv() => match record { Some(bytes) => pending.extend(bytes), None => break },
            Some(event) = events.recv() => match event {
                ChildEvent::Data(id,bytes) if children.contains_key(&id) => for bytes in bytes.chunks(frame::MAX_PAYLOAD) {
                    send(&mut writer, &mut output, MuxFrame::data(id,bytes)?).await?;
                },
                ChildEvent::Packet(id,bytes,host,port) if children.contains_key(&id) => {
                    // Each response datagram is one frame with its own source address.
                    match MuxFrame::packet(id, &host, port, &bytes) {
                        Ok(packet) => send(&mut writer, &mut output, packet).await?,
                        Err(error) => tracing::debug!(%error, "dropped oversized mux UDP response"),
                    }
                }
                ChildEvent::End(id,failed) => if children.remove(&id).is_some() {
                    send(&mut writer, &mut output, MuxFrame::end(id,failed)).await?;
                },
                _ => {},
            },
            _ = tasks.join_next(), if tasks.len() > 1 => {},
            _ = tokio::time::sleep(IDLE), if children.is_empty() => break,
        }
    }
    // Aborting remaining children closes their queues and remote connections.
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn forward(remote: &mut RemoteLink, uplink: ChildUplink) -> Result<(), Error> {
    match uplink {
        ChildUplink::Data(bytes) => remote.write(&bytes).await?,
        ChildUplink::Packet(bytes, host, port) => remote.send_to(&host, port, &bytes).await?,
    }
    Ok(())
}
