use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tokio::net::UdpSocket;
use tokio::time::{Duration, Instant, timeout_at};
use crate::error::Error;

/// How often an unanswered query is sent again.
///
/// Broadcast frames on wifi are neither acknowledged nor retransmitted, and
/// mesh networks often forward them unreliably between nodes, so a single
/// query is easily lost. Repeating it for the whole timeout makes discovery
/// survive that.
const RESEND_INTERVAL: Duration = Duration::from_millis(250);

/// Attempt to find a server, with a timeout of 3 seconds
pub async fn discover(identifier: &'static str, port: u16) -> Result<IpAddr, Error> {
    discover_timeout(identifier, port, Duration::from_secs(3)).await
}

/// Attempt to find a server, with a timeout specified
pub async fn discover_timeout(identifier: &'static str, port: u16, timeout_duration: Duration) -> Result<IpAddr, Error> {
    query(
        identifier,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port),
        timeout_duration
    ).await
}

/// Ask one known address directly whether a server is there, with a timeout.
///
/// Unlike a broadcast this is delivered like any other packet, so it succeeds
/// wherever the network passes ordinary traffic. Useful for trying an address
/// that worked before, ahead of (or instead of) a broadcast.
pub async fn probe(identifier: &'static str, addr: IpAddr, port: u16, timeout_duration: Duration) -> Result<IpAddr, Error> {
    query(identifier, SocketAddr::new(addr, port), timeout_duration).await
}

/// Send the identifier to `target` every RESEND_INTERVAL until a valid reply
/// arrives or the timeout passes. Replies that fail the handshake are ignored
/// rather than ending the search, since another server may still answer.
async fn query(identifier: &'static str, target: SocketAddr, timeout_duration: Duration) -> Result<IpAddr, Error> {
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
        .await
        .map_err(|_| Error::BindFailed)?;
    socket.set_broadcast(true).map_err(|_| Error::BroadcastFailed)?;

    let request = identifier.as_bytes().to_vec();
    let deadline = Instant::now() + timeout_duration;
    let mut recv_buffer = vec![0u8; identifier.len() + 4];
    let mut rejected = false;

    loop {
        socket.send_to(&request, target).await.map_err(|_| Error::BroadcastFailed)?;

        let resend_at = (Instant::now() + RESEND_INTERVAL).min(deadline);

        // Wait for replies until it is time to send again
        loop {
            match timeout_at(resend_at, socket.recv_from(&mut recv_buffer)).await {
                Ok(Ok((bytes_received, reply_from))) => {
                    match parse_reply(identifier, &recv_buffer[..bytes_received.min(recv_buffer.len())], bytes_received) {
                        Some(()) => return Ok(server_address(reply_from)),
                        None => rejected = true,
                    }
                },
                Ok(Err(_)) => return Err(Error::RecvFailed),
                Err(_) => break,
            }
        }

        if Instant::now() >= deadline {
            return Err(if rejected { Error::InvalidIdentifier } else { Error::CouldNotFindServer });
        }
    }
}

/// Check a reply is the identifier followed by a four-byte IPv4 address
fn parse_reply(identifier: &str, reply: &[u8], bytes_received: usize) -> Option<()> {
    if bytes_received != identifier.len() + 4 {
        return None;
    }

    (&reply[..identifier.len()] == identifier.as_bytes()).then_some(())
}

/// The address to connect to: the one the reply came from, not the one
/// written in it.
///
/// The server writes the first address it finds on any of its interfaces,
/// which can be one this client cannot reach (a VPN such as Tailscale, a
/// second network), whereas the reply's source is by definition an address
/// that has just reached this client.
fn server_address(reply_from: SocketAddr) -> IpAddr {
    reply_from.ip()
}
