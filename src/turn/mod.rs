//! The relay of calls (TURN, RFC 8656): it carries the sound and the picture between two devices that do not
//! reach each other, or that do not want to tell their address. It cannot read them. It serves those who
//! have an inbox here, and whoever they call.

mod credentials;
mod http;
mod listeners;
mod relays;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use axum::Router;
use axum::http::StatusCode;
use nostr::prelude::PublicKey;
use nostr_push_server::endpoint::is_public;
use tokio::net::{TcpListener, UdpSocket};
use tokio::task::JoinHandle;
use turn::server::Server;

use self::credentials::Given;
use self::listeners::Shared;
use self::relays::Relays;
use crate::blocks::Blocks;
use crate::config::Config;
use crate::relay::InboxRelay;

/// Where apps ask for credentials.
pub const PATH: &str = "/turn";

pub struct TurnServer {
    pub local: SocketAddr,
    pub url: String,
    host: String,
    address: Option<Ipv4Addr>,
    allow_private: bool,
    shared: Arc<Shared>,
    inboxes: Arc<InboxRelay>,
    blocks: Arc<Blocks>,
    /// It stops once dropped.
    _udp: Server,
    tcp: JoinHandle<()>,
}

type Refusal = (StatusCode, &'static str);

impl TurnServer {
    pub async fn open(
        config: &Config,
        inboxes: Arc<InboxRelay>,
        blocks: Arc<Blocks>,
    ) -> anyhow::Result<Self> {
        let turn = &config.turn;
        let cannot_listen = || format!("cannot listen on {} for calls", turn.listen);
        let tcp = TcpListener::bind(turn.listen).await;
        let tcp = tcp.with_context(cannot_listen)?;
        let local = tcp.local_addr()?;
        let udp = UdpSocket::bind(local).await.with_context(cannot_listen)?;

        let allow_private = turn.allow_private_peers || !config.https;
        let relays = Relays::new(turn.ports.0.clone(), allow_private, turn.bytes_per_person.0);
        let shared = Arc::new(Shared::new(config.host().into(), relays, blocks.clone()));
        let opened = Self {
            local,
            url: config.turn_url(),
            host: config.host().into(),
            address: turn.address,
            allow_private,
            _udp: listeners::serve_udp(&shared, udp).await?,
            tcp: tokio::spawn(listeners::serve_tcp(shared.clone(), tcp)),
            shared,
            inboxes,
            blocks,
        };
        if let Err(e) = opened.find_address().await {
            tracing::error!("calls get no relay for now: {e:#}");
        }
        Ok(opened)
    }

    pub fn router(self: &Arc<Self>) -> Router {
        http::router(self.clone())
    }

    /// What WebRTC takes in `urls`. TCP is for the networks that carry no UDP, such as Tor.
    pub fn addresses(&self) -> [String; 2] {
        let (host, port) = (&self.host, self.local.port());
        ["udp", "tcp"].map(|over| format!("turn:{host}:{port}?transport={over}"))
    }

    /// The relays open now, and how many there may be.
    pub fn relays(&self) -> (usize, usize) {
        (self.shared.relays.count(), self.shared.relays.max())
    }

    /// The bytes of calls since the start.
    pub fn carried(&self) -> u64 {
        self.shared.relays.carried()
    }

    /// Looks it up each time: at home, it may change.
    async fn find_address(&self) -> anyhow::Result<()> {
        let address = match self.address {
            Some(address) => address,
            None => {
                let found = tokio::net::lookup_host((self.host.as_str(), 0)).await;
                let found = found.with_context(|| format!("cannot look up {}", self.host))?;
                let mut found = found.filter_map(|address| match address {
                    SocketAddr::V4(address) => Some(*address.ip()),
                    SocketAddr::V6(_) => None,
                });
                found
                    .find(|ip| self.allow_private || is_public((*ip).into()))
                    .with_context(|| {
                        format!(
                            "{} has no public IPv4 address, set the one of this machine in [turn]",
                            self.host
                        )
                    })?
            }
        };
        self.shared.relays.set_address(address);
        Ok(())
    }

    async fn give(&self, person: PublicKey) -> Result<Given, Refusal> {
        if self.blocks.has_pubkey(&person) {
            return Err((StatusCode::FORBIDDEN, "not welcome here"));
        }
        match self.inboxes.has_inbox(person).await {
            Ok(true) => {}
            Ok(false) => return Err((StatusCode::FORBIDDEN, "you have no inbox here")),
            Err(e) => return Err(internal(e)),
        }
        if !self.shared.relays.has_room_for(&person) {
            return Err((StatusCode::TOO_MANY_REQUESTS, "too much for today"));
        }
        if let Err(e) = self.find_address().await {
            tracing::error!("cannot look up the address of the relay of calls: {e:#}");
            if self.shared.relays.address().is_none() {
                return Err((StatusCode::SERVICE_UNAVAILABLE, "no relay for now"));
            }
        }
        let given = self.shared.credentials.give(person, Instant::now());
        given.map_err(internal)
    }
}

fn internal(error: anyhow::Error) -> Refusal {
    tracing::error!("the relay of calls failed: {error:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

impl Drop for TurnServer {
    fn drop(&mut self) {
        self.tcp.abort();
    }
}
