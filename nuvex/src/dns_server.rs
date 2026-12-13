//! QTYPE-routed UDP and TCP DNS forwarding using the existing Hickory resolvers.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hickory_resolver::proto::op::{Edns, Header, Message, MessageType, OpCode, ResponseCode};
use hickory_resolver::proto::rr::DNSClass;
use hickory_resolver::proto::serialize::binary::{
    BinDecodable, BinDecoder, BinEncodable, BinEncoder,
};
use hickory_resolver::proto::ProtoErrorKind;
use hickory_resolver::TokioResolver;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Semaphore;
use tokio::time::timeout;

const UDP_BUFFER_SIZE: usize = 4096;
const MAX_UDP_PAYLOAD: u16 = 4096;
const MAX_IN_FLIGHT: usize = 1024;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// A first-match-wins route, matching numeric DNS record type codes.
#[derive(Clone)]
pub struct DnsRoute {
    /// `None` matches every QTYPE; `Some(vec![])` matches nothing.
    pub qtypes: Option<Vec<u16>>,
    /// Resolver configuration, caching and transport are owned by the caller.
    pub upstream: Arc<TokioResolver>,
}

/// Serve UDP DNS until the socket fails or the returned future is cancelled.
///
/// Malformed packets, responses, empty question sections and overload are
/// silently dropped. Each accepted datagram runs in a separate bounded task.
/// EDNS(0) negotiates up to 4096 bytes; classic DNS is limited to 512 bytes.
/// The caller should restrict access before exposing a recursive DNS listener.
pub async fn serve_udp(listen: SocketAddr, routes: Arc<Vec<DnsRoute>>) -> io::Result<()> {
    let socket = Arc::new(UdpSocket::bind(listen).await?);
    let permits = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
    let mut buffer = [0_u8; UDP_BUFFER_SIZE];

    loop {
        let (size, peer) = socket.recv_from(&mut buffer).await?;
        // A full receive buffer could contain only a truncated datagram.
        if size == buffer.len() {
            continue;
        }
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            continue;
        };
        let packet = buffer[..size].to_vec();
        let socket = Arc::clone(&socket);
        let routes = Arc::clone(&routes);
        tokio::spawn(async move {
            let _permit = permit;
            let Some(request) = parse_request(&packet) else {
                return;
            };
            let max_payload = request.max_payload().min(MAX_UDP_PAYLOAD);
            let response = answer(&request, &routes).await;
            let Some(wire) = encode_response(&response, max_payload) else {
                return;
            };
            // A failed send affects only this transaction, not the listener.
            let _ = timeout(UPSTREAM_TIMEOUT, socket.send_to(&wire, peer)).await;
        });
    }
}

/// Serve length-prefixed DNS over TCP until the listener fails or is cancelled.
///
/// Connections are limited to 1024 and process frames in order. Each frame has
/// a 30-second I/O deadline, and every upstream lookup has a 5-second deadline.
/// TCP responses are not restricted by the client's UDP EDNS payload size.
pub async fn serve_tcp(listen: SocketAddr, routes: Arc<Vec<DnsRoute>>) -> io::Result<()> {
    let listener = TcpListener::bind(listen).await?;
    let permits = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
    loop {
        let (stream, _) = listener.accept().await?;
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            // Dropping the accepted stream closes an overloaded connection.
            continue;
        };
        let routes = Arc::clone(&routes);
        tokio::spawn(async move {
            let _permit = permit;
            // Connection-local errors must not stop the listening socket.
            let _ = handle_tcp(stream, routes).await;
        });
    }
}

async fn handle_tcp(mut stream: TcpStream, routes: Arc<Vec<DnsRoute>>) -> io::Result<()> {
    loop {
        let frame = async {
            let length = stream.read_u16().await?;
            if length == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty DNS frame",
                ));
            }
            // The 16-bit prefix bounds this allocation to 65535 bytes.
            let mut packet = vec![0_u8; usize::from(length)];
            stream.read_exact(&mut packet).await?;
            Ok::<_, io::Error>(packet)
        };
        let packet = match timeout(TCP_IO_TIMEOUT, frame).await {
            Ok(Ok(packet)) => packet,
            Ok(Err(error)) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "DNS frame timeout")),
        };
        let Some(request) = parse_request(&packet) else {
            // The whole frame has already been consumed, so framing stays valid.
            continue;
        };
        // Each transaction has its own task. Awaiting it preserves response
        // order and prevents a single TCP client from exhausting all permits.
        let routes = Arc::clone(&routes);
        let response = match tokio::spawn(async move { answer(&request, &routes).await }).await {
            Ok(response) => response,
            Err(_) => return Err(io::Error::other("DNS request task failed")),
        };
        let Some(wire) = encode_response(&response, u16::MAX) else {
            continue;
        };
        let length = u16::try_from(wire.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "DNS response too large"))?;
        let write = async {
            stream.write_u16(length).await?;
            stream.write_all(&wire).await
        };
        match timeout(TCP_IO_TIMEOUT, write).await {
            Ok(result) => result?,
            Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "DNS write timeout")),
        }
    }
}

fn parse_request(wire: &[u8]) -> Option<Message> {
    // Check minimum section sizes before Hickory allocates from header counts.
    // A question needs at least a root name and QTYPE/QCLASS (5 bytes), and a
    // resource record at least a root name and its fixed fields (11 bytes).
    let mut decoder = BinDecoder::new(wire);
    let header = Header::read(&mut decoder).ok()?;
    let questions = usize::from(header.query_count());
    let records = usize::from(header.answer_count())
        + usize::from(header.name_server_count())
        + usize::from(header.additional_count());
    if header.message_type() != MessageType::Query
        || questions == 0
        || 12 + questions * 5 + records * 11 > wire.len()
    {
        return None;
    }

    let mut decoder = BinDecoder::new(wire);
    let message = Message::read(&mut decoder).ok()?;
    // Reject trailing garbage as well as incomplete or malformed sections.
    if !decoder.is_empty() || message.queries().is_empty() {
        return None;
    }
    Some(message)
}

fn route_matches_qtype(qtypes: Option<&[u16]>, qtype: u16) -> bool {
    match qtypes {
        None => true,
        Some(qtypes) => qtypes.contains(&qtype),
    }
}

async fn answer(request: &Message, routes: &[DnsRoute]) -> Message {
    let mut response = Message::new();
    response
        .set_id(request.id())
        .set_message_type(MessageType::Response)
        .set_op_code(request.op_code())
        .set_authoritative(request.authoritative())
        .set_truncated(false)
        .set_recursion_desired(request.recursion_desired())
        .set_checking_disabled(request.checking_disabled())
        .set_authentic_data(false)
        .set_recursion_available(true)
        .add_queries(request.queries().iter().cloned());

    if request.extensions().is_some() {
        // Do not echo arbitrary request options (cookies, ECS, padding, etc.).
        let mut edns = Edns::new();
        edns.set_version(0)
            .set_max_payload(MAX_UDP_PAYLOAD)
            .set_dnssec_ok(
                request
                    .extensions()
                    .as_ref()
                    .is_some_and(|value| value.flags().dnssec_ok),
            );
        response.set_edns(edns);
    }

    let Some(question) = request.queries().first() else {
        return response;
    };
    // Hickory decodes unnamed numeric types as RecordType::Unknown(code).
    // Keep that value intact rather than restricting queries to A/AAAA.
    let record_type = question.query_type();
    let qtype = u16::from(record_type);
    let route = routes
        .iter()
        .find(|route| route_matches_qtype(route.qtypes.as_deref(), qtype));
    let Some(route) = route else {
        response.set_response_code(ResponseCode::Refused);
        return response;
    };

    if request.op_code() != OpCode::Query {
        response.set_response_code(ResponseCode::NotImp);
    } else if request.version() != 0 {
        response.set_response_code(ResponseCode::BADVERS);
    } else if question.query_class() != DNSClass::IN {
        // Resolver::lookup is an Internet-class lookup; never mislabel it.
        response.set_response_code(ResponseCode::Refused);
    } else {
        let lookup = route.upstream.lookup(question.name().clone(), record_type);
        match timeout(UPSTREAM_TIMEOUT, lookup).await {
            Ok(Ok(lookup)) => {
                // Preserve each record's owner, type, class, TTL and RDATA,
                // including CNAMEs and opaque data for unknown record types.
                response.add_answers(lookup.record_iter().cloned());
            }
            Ok(Err(error)) => match error.proto().map(|error| error.kind()) {
                Some(ProtoErrorKind::NoRecordsFound {
                    response_code,
                    soa,
                    authorities,
                    ..
                }) => {
                    response.set_response_code(*response_code);
                    if let Some(soa) = soa {
                        response.add_name_server(soa.as_ref().clone().into_record_of_rdata());
                    }
                    if let Some(authorities) = authorities {
                        response.add_name_servers(authorities.iter().cloned());
                    }
                }
                _ => {
                    response.set_response_code(ResponseCode::ServFail);
                }
            },
            Err(_) => {
                response.set_response_code(ResponseCode::ServFail);
            }
        }
    }
    response
}

fn encode_response(response: &Message, max_payload: u16) -> Option<Vec<u8>> {
    let mut wire = Vec::with_capacity(usize::from(max_payload));
    let mut encoder = BinEncoder::new(&mut wire);
    encoder.set_max_size(max_payload);
    // Hickory rolls back an incomplete RR, updates section counts, and sets TC
    // when records do not fit. Never truncate the serialized bytes directly.
    // If the question section alone cannot fit, silently drop the response.
    response.emit(&mut encoder).ok()?;
    Some(wire)
}

#[cfg(test)]
mod tests {
    use super::{parse_request, route_matches_qtype};

    fn valid_query() -> Vec<u8> {
        // ID 0x1234, standard query, one question: a. IN A.
        vec![
            0x12, 0x34, 0x01, 0x00, // ID, flags
            0x00, 0x01, // QDCOUNT
            0x00, 0x00, // ANCOUNT
            0x00, 0x00, // NSCOUNT
            0x00, 0x00, // ARCOUNT
            0x01, b'a', 0x00, // QNAME
            0x00, 0x01, // QTYPE A
            0x00, 0x01, // QCLASS IN
        ]
    }

    #[test]
    fn qtype_routes_match_numeric_codes_and_wildcards() {
        assert!(route_matches_qtype(None, 1));
        assert!(route_matches_qtype(None, u16::MAX));
        assert!(route_matches_qtype(Some(&[1, 28, 65_000]), 28));
        assert!(route_matches_qtype(Some(&[1, 28, 65_000]), 65_000));
        assert!(!route_matches_qtype(Some(&[1, 28, 65_000]), 2));
        assert!(!route_matches_qtype(Some(&[]), 1));
    }

    #[test]
    fn parses_a_complete_minimal_query() {
        let request = parse_request(&valid_query()).expect("complete query should parse");
        assert_eq!(request.queries().len(), 1);
    }

    #[test]
    fn rejects_truncated_and_empty_question_packets() {
        assert!(parse_request(&[0; 11]).is_none());

        let mut no_questions = valid_query();
        no_questions[4] = 0;
        no_questions[5] = 0;
        assert!(parse_request(&no_questions).is_none());

        let truncated_name = valid_query();
        assert!(parse_request(&truncated_name[..14]).is_none());

        let truncated_question = valid_query();
        assert!(parse_request(&truncated_question[..18]).is_none());
    }

    #[test]
    fn rejects_impossible_record_counts_and_non_query_packets() {
        let mut impossible_record = valid_query();
        impossible_record[7] = 1; // ANCOUNT = 1, but no RR bytes follow.
        assert!(parse_request(&impossible_record).is_none());

        let mut response = valid_query();
        response[2] |= 0x80; // QR = response.
        assert!(parse_request(&response).is_none());
    }

    #[test]
    fn rejects_trailing_bytes_after_a_complete_query() {
        let mut trailing = valid_query();
        trailing.push(0);
        assert!(parse_request(&trailing).is_none());
    }
}
