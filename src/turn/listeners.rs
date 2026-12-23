use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nostr::prelude::PublicKey;
use nostr_push_server::limits::{AddressLimiter, Bucket, Rate, network_of};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Notify;
use turn::Error;
use turn::auth::{AuthHandler, generate_auth_key};
use turn::relay::RelayAddressGenerator;
use turn::server::Server;
use turn::server::config::{ConnConfig, ServerConfig};
use turn::stream::StreamConn;
use webrtc_util::conn::Conn;

use super::credentials::Credentials;
use super::relays::Relays;
use crate::blocks::Blocks;

/// What a call asks of the server: a few tens of requests at its start, then one now and then.
const REQUESTS: Rate = Rate {
    capacity: 200,
    refill: Duration::from_millis(200),
};

/// All addresses together: one in UDP can be forged, and the server remembers each request for an hour.
const ALL_REQUESTS: Rate = Rate {
    capacity: 1000,
    refill: Duration::from_millis(20),
};

const MAX_STREAMS: usize = 512;
const MAX_STREAMS_PER_NETWORK: usize = 32;

/// For a stream to open a relay.
const SILENCE_WITHOUT_RELAY: Duration = Duration::from_secs(30);

/// A relay has to be asked for again every ten minutes.
const SILENCE: Duration = Duration::from_secs(660);

pub struct Shared {
    pub realm: String,
    pub credentials: Credentials,
    pub relays: Arc<Relays>,
    blocks: Arc<Blocks>,
    requests: AddressLimiter,
    all_requests: Mutex<Bucket>,
    streams: Mutex<HashMap<IpAddr, usize>>,
}

impl Shared {
    pub fn new(realm: String, relays: Relays, blocks: Arc<Blocks>) -> Self {
        Self {
            realm,
            credentials: Credentials::default(),
            relays: Arc::new(relays),
            blocks,
            requests: AddressLimiter::new(REQUESTS),
            all_requests: Mutex::new(Bucket::full(ALL_REQUESTS, Instant::now())),
            streams: Mutex::default(),
        }
    }

    /// Whether to look at `packet`. What a call carries only goes through a relay that is open: the first
    /// two bits tell it from a STUN message, and two others tell a request (RFC 8656, 8489).
    fn lets_in(&self, packet: &[u8], from: IpAddr) -> bool {
        let [first, second, ..] = packet else {
            return false;
        };
        match first >> 6 {
            0 if first & 1 == 0 && second & 0x10 == 0 => {
                let now = Instant::now();
                !self.blocks.has_address(from)
                    && self.requests.allow(from, now)
                    && self.all_requests.lock().unwrap().take(ALL_REQUESTS, now)
            }
            0 | 1 => true,
            _ => false,
        }
    }

    async fn start(&self, conn: Arc<dyn Conn + Send + Sync>, entrance: Arc<Entrance>) -> Server {
        let config = ServerConfig {
            conn_configs: vec![ConnConfig {
                conn,
                relay_addr_generator: Box::new(Opening(entrance.clone())),
            }],
            realm: self.realm.clone(),
            auth_handler: entrance,
            // its default
            channel_bind_timeout: Duration::ZERO,
            alloc_close_notify: None,
        };
        Server::new(config)
            .await
            .expect("the realm and the relays were checked")
    }
}

/// Where requests come in, one after the other: the UDP socket, or a TCP stream.
pub struct Entrance {
    shared: Arc<Shared>,
    /// Whose credential the last request had. `turn` checks it, then opens a relay without saying for whom.
    asking: Mutex<Option<PublicKey>>,
    relays: AtomicUsize,
}

impl Entrance {
    fn new(shared: &Arc<Shared>) -> Arc<Self> {
        Arc::new(Self {
            shared: shared.clone(),
            asking: Mutex::default(),
            relays: AtomicUsize::default(),
        })
    }

    pub fn opened(&self) {
        self.relays.fetch_add(1, Relaxed);
    }

    pub fn closed(&self) {
        self.relays.fetch_sub(1, Relaxed);
    }
}

impl AuthHandler for Entrance {
    fn auth_handle(&self, username: &str, realm: &str, _: SocketAddr) -> Result<Vec<u8>, Error> {
        let found = self.shared.credentials.find(username, Instant::now());
        let found = found.filter(|(owner, _)| !self.shared.blocks.has_pubkey(owner));
        let (owner, password) = found.ok_or_else(|| Error::Other("unknown credential".into()))?;
        *self.asking.lock().unwrap() = Some(owner);
        Ok(generate_auth_key(username, realm, &password))
    }
}

struct Opening(Arc<Entrance>);

#[async_trait]
impl RelayAddressGenerator for Opening {
    fn validate(&self) -> Result<(), Error> {
        Ok(())
    }

    fn supports_family(&self, use_ipv4: bool) -> bool {
        use_ipv4
    }

    async fn allocate_conn(
        &self,
        _: bool,
        port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), Error> {
        let asking = *self.0.asking.lock().unwrap();
        let owner = asking.ok_or_else(|| Error::Other("nobody asks".into()))?;
        let relay = self.0.shared.relays.open(owner, port, self.0.clone()).await;
        let relay = relay.map_err(|e| Error::Other(e.to_string()))?;
        let address = relay.address;
        Ok((Arc::new(relay), address))
    }
}

fn canonical(address: SocketAddr) -> SocketAddr {
    SocketAddr::new(address.ip().to_canonical(), address.port())
}

struct Datagrams {
    socket: UdpSocket,
    local: SocketAddr,
    shared: Arc<Shared>,
}

pub async fn serve_udp(shared: &Arc<Shared>, socket: UdpSocket) -> anyhow::Result<Server> {
    let datagrams = Datagrams {
        local: socket.local_addr()?,
        socket,
        shared: shared.clone(),
    };
    Ok(shared
        .start(Arc::new(datagrams), Entrance::new(shared))
        .await)
}

#[async_trait]
impl Conn for Datagrams {
    async fn connect(&self, _: SocketAddr) -> webrtc_util::Result<()> {
        Ok(())
    }

    async fn recv(&self, buf: &mut [u8]) -> webrtc_util::Result<usize> {
        Ok(self.recv_from(buf).await?.0)
    }

    /// Never fails: `turn` would stop for everyone.
    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        loop {
            match self.socket.recv_from(buf).await {
                Ok((size, from)) => {
                    let from = canonical(from);
                    if self.shared.lets_in(&buf[..size], from.ip()) {
                        return Ok((size, from));
                    }
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    async fn send(&self, _: &[u8]) -> webrtc_util::Result<usize> {
        Err(webrtc_util::Error::Other(
            "this socket has many peers".into(),
        ))
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> webrtc_util::Result<usize> {
        let target = match target.ip() {
            IpAddr::V4(ip) if self.local.is_ipv6() => {
                SocketAddr::new(ip.to_ipv6_mapped().into(), target.port())
            }
            _ => target,
        };
        Ok(self.socket.send_to(buf, target).await?)
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(self.local)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    /// `turn` asks for it at the end of each relay, and the others still use it.
    async fn close(&self) -> webrtc_util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// One of the streams a network may have.
struct Place {
    network: IpAddr,
    shared: Arc<Shared>,
}

impl Place {
    fn take(shared: &Arc<Shared>, network: IpAddr) -> Option<Self> {
        let mut streams = shared.streams.lock().unwrap();
        let taken = streams.get(&network).copied().unwrap_or_default();
        if taken >= MAX_STREAMS_PER_NETWORK || streams.values().sum::<usize>() >= MAX_STREAMS {
            return None;
        }
        streams.insert(network, taken + 1);
        Some(Self {
            network,
            shared: shared.clone(),
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut streams = self.shared.streams.lock().unwrap();
        if let Some(taken) = streams.get_mut(&self.network) {
            *taken -= 1;
            if *taken == 0 {
                streams.remove(&self.network);
            }
        }
    }
}

struct Stream {
    messages: StreamConn<TcpStream>,
    from: SocketAddr,
    entrance: Arc<Entrance>,
    ended: Arc<Notify>,
}

/// Until it is dropped, with the streams it has.
pub async fn serve_tcp(shared: Arc<Shared>, listener: TcpListener) {
    let mut streams = tokio::task::JoinSet::new();
    loop {
        while streams.try_join_next().is_some() {}
        let Ok((stream, from)) = listener.accept().await else {
            // Such as too many open files.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let from = canonical(from);
        if shared.blocks.has_address(from.ip()) {
            continue;
        }
        if let Some(place) = Place::take(&shared, network_of(from.ip())) {
            streams.spawn(serve_stream(shared.clone(), stream, from, place));
        }
    }
}

async fn serve_stream(shared: Arc<Shared>, stream: TcpStream, from: SocketAddr, _place: Place) {
    let Ok(local) = stream.local_addr() else {
        return;
    };
    let _ = stream.set_nodelay(true);
    let entrance = Entrance::new(&shared);
    let ended = Arc::new(Notify::new());
    let stream = Stream {
        messages: StreamConn::new(stream, local, from),
        from,
        entrance: entrance.clone(),
        ended: ended.clone(),
    };
    // It stops once dropped.
    let _server = shared.start(Arc::new(stream), entrance).await;
    ended.notified().await;
}

#[async_trait]
impl Conn for Stream {
    async fn connect(&self, _: SocketAddr) -> webrtc_util::Result<()> {
        Ok(())
    }

    async fn recv(&self, buf: &mut [u8]) -> webrtc_util::Result<usize> {
        Ok(self.recv_from(buf).await?.0)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        let error = loop {
            let silence = match self.entrance.relays.load(Relaxed) {
                0 => SILENCE_WITHOUT_RELAY,
                _ => SILENCE,
            };
            match tokio::time::timeout(silence, self.messages.recv(buf)).await {
                Ok(Ok(size)) => {
                    if self.entrance.shared.lets_in(&buf[..size], self.from.ip()) {
                        return Ok((size, self.from));
                    }
                }
                Ok(Err(e)) => break e,
                Err(_) => break webrtc_util::Error::ErrTimeout,
            }
        };
        self.ended.notify_one();
        Err(error)
    }

    async fn send(&self, buf: &[u8]) -> webrtc_util::Result<usize> {
        self.messages.send(buf).await
    }

    async fn send_to(&self, buf: &[u8], _: SocketAddr) -> webrtc_util::Result<usize> {
        self.messages.send(buf).await
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        self.messages.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.from)
    }

    /// The answer to who closes their relay comes after it.
    async fn close(&self) -> webrtc_util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::Block;

    const REQUEST: [u8; 4] = [0, 3, 0, 0];
    const INDICATION: [u8; 4] = [0, 0x16, 0, 0];
    const CHANNEL_DATA: [u8; 4] = [0x40, 0, 0, 0];

    #[test]
    fn counts_the_requests_and_not_what_a_call_carries() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = Arc::new(Blocks::load(dir.path()).unwrap());
        let relays = Relays::new(61000..=61049, false, 1_000_000);
        let shared = Shared::new("example.com".into(), relays, blocks.clone());
        let (first, second) = ([192, 0, 2, 1].into(), [192, 0, 2, 2].into());

        let allowed = (0..1000).filter(|_| shared.lets_in(&REQUEST, first));
        assert!((200..250).contains(&allowed.count()));
        assert!(shared.lets_in(&INDICATION, first));
        assert!(shared.lets_in(&CHANNEL_DATA, first));
        assert!(shared.lets_in(&REQUEST, second));
        assert!(!shared.lets_in(b"\x80 RTP", second));
        assert!(!shared.lets_in(b"", second));

        let target = "192.0.2.2".parse().unwrap();
        let (reason, at) = (None, 0);
        (blocks.add(Block { target, reason, at })).unwrap();
        assert!(!shared.lets_in(&REQUEST, second));
    }

    #[test]
    fn a_network_has_a_few_streams() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = Arc::new(Blocks::load(dir.path()).unwrap());
        let relays = Relays::new(61000..=61049, false, 1_000_000);
        let shared = Arc::new(Shared::new("example.com".into(), relays, blocks));
        let network = [192, 0, 2, 1].into();
        let mut places: Vec<_> = (0..MAX_STREAMS_PER_NETWORK)
            .map(|_| Place::take(&shared, network).unwrap())
            .collect();
        assert!(Place::take(&shared, network).is_none());
        assert!(Place::take(&shared, [192, 0, 2, 2].into()).is_some());
        places.pop();
        assert!(Place::take(&shared, network).is_some());
        places.clear();
        assert!(shared.streams.lock().unwrap().is_empty());
    }
}
